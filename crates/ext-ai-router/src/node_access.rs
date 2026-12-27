//! What each node's forwarder holds: the AI router with the node's own key, and the digests of its Instances' active
//! credentials ([`orbit_ai_forwarder::Access`]). Model traffic itself never passes here.
//!
//! A node asks for all of it when it connects, when the Hub came back, and when the Hub says that something changed. All
//! answers share one sequence and are read from the records inside it, so one that is numbered later never says something
//! older. A change is recorded before the node is told, so the node's next answer holds it.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

use laravel::container::Inject;
use orbit_ai_forwarder::{
    CredentialDecision, CredentialRequest, Router, RouterKey, Snapshot, Version,
};
use orbit_bus_proto::{Refusal as BusRefusal, fleet::Notice};
use orbit_extension::{Host, HostResult, NodeFacts, Refusal};
use orbit_hub_core::AppState;
use orbit_hub_core::asks::{self, Failure};
use orbit_proto::ask;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::{credentials::InstanceCredentials, router_keys};

/// This Hub process's sequence of answers.
static SEQUENCE: LazyLock<(Uuid, Mutex<u64>)> = LazyLock::new(|| (Uuid::new_v4(), Mutex::new(0)));

/// Tells `node` that what it may do changed. The change is committed already.
pub(crate) async fn changed(host: &dyn Host, node: &str) {
    host.notify(Some(node), Notice::ModelAccess).await;
}

/// Tells every node that what it may do changed.
pub(crate) async fn announce(host: &dyn Host) {
    host.notify(None, Notice::ModelAccess).await;
}

fn failure(refusal: Refusal) -> Failure {
    match refusal.status {
        // The node cannot help it, and the Hub's log says why.
        500.. => Failure::Failed(refusal.code.to_owned()),
        _ => Failure::Refused(BusRefusal::new(refusal.code, refusal.message)),
    }
}

/// Answers the nodes from now on, whatever the extension's switch says: annotations use the same credentials.
pub(crate) async fn answer_nodes(host: &Inject<dyn Host>) -> HostResult<()> {
    let state = laravel::resolve::<AppState>()
        .await
        .map_err(|_| unavailable())?;
    let states = host.clone();
    state.asks.on(ask::MODEL_ACCESS, move |node, _| {
        let host = states.clone();
        async move { answer_state(host, node).await.map_err(failure) }
    });
    let credentials = host.clone();
    state.asks.on(ask::MODEL_CREDENTIAL, move |node, payload| {
        let host = credentials.clone();
        async move {
            let request: CredentialRequest = asks::read(&payload)?;
            Ok::<_, Failure>(answer_credential(&*host, &node, request).await)
        }
    });
    Ok(())
}

async fn answer_state(host: Inject<dyn Host>, node: String) -> HostResult<Snapshot> {
    let state = current_state(&*host, &node).await?;
    if state.router_pending {
        // The router can take seconds to answer, or be away. The node has everything else by now, and is told again once it
        // has its key.
        laravel::task::spawn(async move {
            let accepted = async {
                let accepted = router_keys::ensure(&*host, &node).await?;
                tell(&*host, accepted).await;
                Ok::<_, Refusal>(())
            };
            if let Err(error) = accepted.await {
                tracing::warn!(%node, code = error.code, "the node's AI router key is not ready");
            }
        });
    }
    Ok(state)
}

/// The complete state of `node`, as recorded now.
pub(crate) async fn current_state(host: &dyn Host, node: &str) -> HostResult<Snapshot> {
    let mut revision = SEQUENCE.1.lock().await;
    *revision += 1;
    let version = Version {
        hub: SEQUENCE.0,
        revision: *revision,
    };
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
        state.router = router_keys::registered(host, node)
            .await?
            .map(|router| Router {
                url: router.url,
                key: RouterKey::new(router.key.expose().to_owned()),
            });
        state.router_pending = state.router.is_none();
    }
    Ok(state)
}

/// Tells each node that the router accepts its key from now on.
async fn tell(host: &dyn Host, accepted: Vec<String>) {
    for node in accepted {
        changed(host, &node).await;
    }
}

/// Brings the router's node keys up to date ([`router_keys::reconcile`]) and tells each node that got a new one.
pub(crate) async fn reconcile_routers(host: &dyn Host) -> HostResult<()> {
    let accepted = router_keys::reconcile(host).await?;
    tell(host, accepted).await;
    Ok(())
}

async fn answer_credential(
    host: &dyn Host,
    node: &str,
    request: CredentialRequest,
) -> CredentialDecision {
    let decision = credential_decision(host, node, request).await;
    // The first clone of a Mac makes it a node that runs Instances, after its last answer: it has a router key to ask for.
    if matches!(decision, CredentialDecision::Issued { .. }) {
        changed(host, node).await;
    }
    decision
}

/// Answers `node`'s request for the credential of one of its Instances.
pub(super) async fn credential_decision(
    host: &dyn Host,
    node: &str,
    request: CredentialRequest,
) -> CredentialDecision {
    let result = async {
        let request = Some(request).filter(|request| request.instance_id > 0);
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
