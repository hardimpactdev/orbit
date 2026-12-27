//! What each node's forwarder holds, kept equal to the Hub's record: the AI router with the node's own key, and the
//! digests of its Instances' active credentials ([`orbit_ai_forwarder::Access`]). Model traffic itself never passes here.
//!
//! A node asks for its complete state when it connects and when the Hub announces a change for every node. Between those,
//! each change goes to the one node it concerns. Snapshots and updates of all nodes share one sequence: a snapshot is
//! read and sent inside it, and a change is recorded before its update takes a place, so a node that applies them in order
//! ends with the record.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

use async_nats::Client;
use axum::body::Bytes;
use laravel::container::Inject;
use orbit_ai_forwarder::{
    Change, CredentialDecision, CredentialRequest, SealedRouter, Snapshot, Update, Version,
    access_changed, access_subject, access_updates, credential_subject,
};
use orbit_extension::{Host, HostResult, NodeFacts, Refusal};
use orbit_hub_core::node_requests::{NodeRequest, NodeRequests};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::{credentials::InstanceCredentials, router_keys};

/// This Hub process's sequence of snapshots and updates.
static SEQUENCE: LazyLock<(Uuid, Mutex<u64>)> = LazyLock::new(|| (Uuid::new_v4(), Mutex::new(0)));

fn advance(revision: &mut u64) -> Version {
    *revision += 1;
    Version {
        hub: SEQUENCE.0,
        revision: *revision,
    }
}

/// Tells `node` about a change that is already recorded. A node that misses it reconnects, which brings a snapshot.
pub(crate) async fn push(host: &dyn Host, node: &str, change: Change) {
    send(host, node, &mut *SEQUENCE.1.lock().await, change).await;
}

/// Sends the next update of the sequence, which the caller holds.
async fn send(host: &dyn Host, node: &str, revision: &mut u64, change: Change) {
    let update = Update {
        version: advance(revision),
        change,
    };
    let sent = async {
        let payload = serde_json::to_vec(&update).map_err(|_| unavailable())?;
        host.nats()?
            .publish(access_updates(host.subject_prefix(), node), payload.into())
            .await
            .map_err(|_| unavailable())
    };
    if let Err(error) = sent.await {
        tracing::warn!(node, code = error.code, "model access update not sent");
    }
}

/// Asks every node to fetch its complete state again.
pub(crate) async fn announce(host: &dyn Host) -> HostResult<()> {
    host.nats()?
        .publish(access_changed(host.subject_prefix()), Bytes::new())
        .await
        .map_err(|_| unavailable())
}

/// The one responder of this Hub for its nodes' state and credential requests.
#[derive(Debug, Default)]
pub(crate) struct Responder(tokio::sync::OnceCell<()>);

impl Responder {
    /// Serves the nodes from now on, whatever the extension's switch says: annotations use the same credentials.
    pub(crate) async fn start(&self, host: &Inject<dyn Host>) -> HostResult<()> {
        self.0
            .get_or_try_init(|| async {
                let nats = host.nats()?;
                serve(host.clone(), &nats).await
            })
            .await
            .copied()
    }
}

async fn serve(host: Inject<dyn Host>, nats: &Client) -> HostResult<()> {
    use laravel::context::Context;
    use laravel_core::context::Internals as _;

    let prefix = host.subject_prefix();
    let mut states = NodeRequests::subscribe(nats, access_subject(prefix, "*"))
        .await
        .map_err(|_| unavailable())?;
    let mut credentials = NodeRequests::subscribe(nats, credential_subject(prefix, "*"))
        .await
        .map_err(|_| unavailable())?;
    // SUB is queued before the announcement on the same client. Waiting for a flush here would block the extension
    // switch indefinitely while the broker is offline.
    let shutting_down = Context::current().ok_or_else(unavailable)?.shutdown();
    laravel::task::background(async move {
        let host = &*host;
        tokio::select! {
            biased;
            () = shutting_down => (),
            () = states.serve(64, |request| answer_state(host, request)) =>
                orbit_hub_core::ready::fail("AI Router node state subscription", "the subscription ended"),
            () = credentials.serve(64, |request| answer_credential(host, request)) =>
                orbit_hub_core::ready::fail("AI Router credential subscription", "the subscription ended"),
        }
        Ok(())
    })
    .map_err(|_| unavailable())
}

async fn answer_state(host: &dyn Host, request: NodeRequest) -> HostResult<()> {
    let NodeRequest { node, reply, .. } = request;
    let pending = {
        let mut revision = SEQUENCE.1.lock().await;
        let state = state(host, &node, advance(&mut revision)).await?;
        reply.json(&state).await.map_err(|_| unavailable())?;
        state.router_pending
    };
    // The router can take seconds to answer, or be away. The node has everything else by now, and asks again.
    if pending {
        let accepted = router_keys::ensure(host, &node).await?;
        deliver(host, accepted).await?;
        push_router(host, &node).await?;
    }
    Ok(())
}

/// The complete state of `node`, as recorded now. Called inside the sequence.
async fn state(host: &dyn Host, node: &str, version: Version) -> HostResult<Snapshot> {
    let facts = host.node(node).await?;
    let mut state = Snapshot {
        version,
        origin: host.node_http_address(),
        models: serves_models(host).await?,
        router: None,
        router_pending: false,
        credentials: BTreeMap::new(),
        unissued: BTreeSet::new(),
        instances: BTreeSet::new(),
    };
    let Some(facts) = facts else {
        return Ok(state);
    };
    InstanceCredentials::on_node(&facts, &mut state).await?;
    if state.models && runs_instances(&facts) {
        state.router = match router_keys::registered(host, node).await? {
            Some(router) => seal(node, router).await?,
            None => None,
        };
        state.router_pending = state.router.is_none();
    }
    Ok(state)
}

/// [`state`], as a node that asks now receives it.
#[cfg(feature = "test-fixtures")]
pub(crate) async fn current_state(host: &dyn Host, node: &str) -> HostResult<Snapshot> {
    let mut revision = SEQUENCE.1.lock().await;
    state(host, node, advance(&mut revision)).await
}

/// Sends `node` its router and key as recorded now. It reads them and the switch inside the sequence, so a router the Hub
/// gives up meanwhile never arrives after its successor, and none arrives after the snapshot of a disabled extension.
/// False when there is nothing to send.
async fn push_router(host: &dyn Host, node: &str) -> HostResult<bool> {
    let mut revision = SEQUENCE.1.lock().await;
    if !host.extension_enabled(crate::SLUG).await? {
        return Ok(false);
    }
    let router = match router_keys::registered(host, node).await? {
        Some(router) => seal(node, router).await?,
        None => None,
    };
    let Some(router) = router else {
        return Ok(false);
    };
    send(host, node, &mut revision, Change::Router { router }).await;
    Ok(true)
}

/// Sends each node the key the router accepts from now on. The node may have stopped asking for it.
async fn deliver(host: &dyn Host, accepted: Vec<String>) -> HostResult<()> {
    for node in accepted {
        push_router(host, &node).await?;
    }
    Ok(())
}

/// Brings the router's node keys up to date ([`router_keys::reconcile`]) and sends each new one to its node.
pub(crate) async fn reconcile_routers(host: &dyn Host) -> HostResult<()> {
    let accepted = router_keys::reconcile(host).await?;
    deliver(host, accepted).await
}

/// Seals the key to the node, as every secret the Hub sends to a node. None before the node reported its seal key.
async fn seal(node: &str, router: router_keys::NodeRouter) -> HostResult<Option<SealedRouter>> {
    let recipient = orbit_hub_core::db::node_seal_key(node)
        .await
        .map_err(|_| unavailable())?
        .flatten();
    let Some(recipient) = recipient else {
        return Ok(None);
    };
    let sealed_key = orbit_proto::seal::seal(&recipient, router.key.expose().as_bytes())
        .map_err(|_| unavailable())?;
    Ok(Some(SealedRouter {
        url: router.url,
        sealed_key,
    }))
}

async fn answer_credential(host: &dyn Host, request: NodeRequest) -> HostResult<()> {
    let decision = credential_decision(host, &request.node, &request.payload).await;
    let provisioned = matches!(decision, CredentialDecision::Issued { .. });
    request
        .reply
        .json(&decision)
        .await
        .map_err(|_| unavailable())?;
    // The first clone of a Mac makes it a node that runs Instances, after its last snapshot. Without a key to send, a new
    // snapshot tells the node that one is on its way, and the node asks until it has it.
    if provisioned && serves_models(host).await? && !push_router(host, &request.node).await? {
        push(host, &request.node, Change::Resync).await;
    }
    Ok(())
}

/// Answers the credential request on an authenticated node's subject.
pub(super) async fn credential_decision(
    host: &dyn Host,
    node: &str,
    payload: &[u8],
) -> CredentialDecision {
    let result = async {
        let request = serde_json::from_slice::<CredentialRequest>(payload)
            .ok()
            .filter(|request| request.instance_id > 0);
        let facts = host.node(node).await?.filter(runs_instances);
        let (Some(request), Some(facts)) = (request, facts) else {
            return Ok(CredentialDecision::InstanceDenied);
        };
        // A Mac's clones have no annotation door of their own without models.
        if facts.platform == "macos" && !serves_models(host).await? {
            return Ok(CredentialDecision::Unavailable);
        }
        InstanceCredentials::fetch(host, node, request.instance_id).await
    };
    result.await.unwrap_or_else(|error: Refusal| {
        tracing::warn!(code = error.code, "AI Router credential unavailable");
        CredentialDecision::Unavailable
    })
}

/// Whether the fleet serves models: the extension is on and set up.
pub(crate) async fn serves_models(host: &dyn Host) -> HostResult<bool> {
    Ok(host.extension_enabled(crate::SLUG).await? && configured(host).await?)
}

pub(crate) async fn configured(host: &dyn Host) -> HostResult<bool> {
    Ok(host
        .database()?
        .query("SELECT 1 FROM ai_router_setups WHERE id = 1")
        .select_one()
        .await
        .map_err(crate::lifecycle::database_error)?
        .is_some())
}

pub(crate) fn linux_app_dev(node: &NodeFacts) -> bool {
    node.platform == "linux" && node.roles.iter().any(|role| role == "app-dev")
}

/// Whether `node` holds Instances that reach models: a Linux `app-dev` node, or a Mac with a recorded `VMPal` task clone.
/// Even a Mac without VMs has a concurrency limit, so only a recorded clone counts.
pub(crate) fn runs_instances(node: &NodeFacts) -> bool {
    linux_app_dev(node) || (node.platform == "macos" && node.task_vm_count > 0)
}

fn unavailable() -> Refusal {
    Refusal::new(
        503,
        "ai_router.node_state_unavailable",
        "The nodes' AI Router state could not be read or sent.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(platform: &str, roles: &[&str], task_vm_count: usize) -> NodeFacts {
        NodeFacts {
            name: "node".into(),
            platform: platform.into(),
            online: true,
            private_address: None,
            wireguard_peer: true,
            wireguard_address: None,
            serves_routes: false,
            roles: roles.iter().map(|role| (*role).into()).collect(),
            vm_templates: Vec::new(),
            ready_templates: None,
            task_priority: 0,
            task_vm_count,
            max_concurrent_vms: 2,
            task_instances: None,
            task_slots: None,
        }
    }

    /// Only these nodes get a router key and their Instances' credentials.
    #[test]
    fn app_dev_nodes_and_macs_with_a_task_clone_run_instances() {
        assert!(runs_instances(&node("linux", &["app-dev"], 0)));
        assert!(runs_instances(&node("macos", &[], 1)));
        for other in [
            node("macos", &[], 0),
            node("macos", &["app-dev"], 0),
            node("linux", &["app-prod"], 0),
            node("linux", &[], 1),
            node("ipados", &[], 0),
        ] {
            assert!(!runs_instances(&other), "{other:?}");
        }
    }
}
