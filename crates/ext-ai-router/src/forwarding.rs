//! What the Hub answers a node's agent about model forwarding: whether it is active, and the Instance credentials. The
//! nodes send model requests to the AI router themselves ([`crate::node_access`]).
//!
//! The Hub answers Fetch and Verify for a Linux app-dev node and for a Mac with a recorded `VMPal` task clone, since even
//! Macs without VMs have a concurrency limit. Each request rechecks the authenticated node and the Instance, including
//! after teardown.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use axum::body::Bytes;
use laravel::container::Inject;
use orbit_ai_forwarder::{CredentialDecision, CredentialRequest};
use orbit_extension::{Host, HostResult, NodeFacts, Notice, Refusal};
use orbit_hub_core::AppState;
use orbit_hub_core::asks::{self, Failure};
use orbit_hub_core::node_requests::{NodeRequest, NodeRequests};
use orbit_proto::ask;

use crate::credentials::InstanceCredentials;

/// The subscriptions for forwarding activation and for Instance credentials, and the same over the message bus.
#[derive(Default)]
pub(crate) struct ForwardingResponder {
    worker: tokio::sync::Mutex<Option<Worker>>,
    credentials: tokio::sync::OnceCell<()>,
    /// Held while [`Self::models_enabled`] is brought up to date, never while anything waits for NATS.
    switching: tokio::sync::Mutex<()>,
    models_enabled: Arc<AtomicBool>,
}

struct Worker {
    stop: tokio::sync::oneshot::Sender<()>,
    done: tokio::sync::oneshot::Receiver<()>,
}

impl ForwardingResponder {
    /// Brings what the nodes hear in line with the records: first over the message bus, and then over NATS, which can keep this
    /// waiting for as long as its broker is away.
    pub(crate) async fn reconcile(&self, host: Inject<dyn Host>) -> HostResult<()> {
        let nats = host.nats()?;
        self.switch(&*host).await?;
        // A switch before this one may still wait for NATS here.
        let mut worker = self.worker.lock().await;
        // And a later one may have changed it meanwhile.
        let enabled = self.models_enabled.load(Ordering::Acquire);
        self.credentials
            .get_or_try_init(|| {
                start_credentials(host.clone(), &nats, Arc::clone(&self.models_enabled))
            })
            .await?;
        if enabled {
            if !worker.as_mut().is_some_and(|worker| {
                matches!(
                    worker.done.try_recv(),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                )
            }) {
                *worker = Some(start_responder(host.clone(), &nats).await?);
            }
        } else if let Some(worker) = worker.take() {
            let _ = worker.stop.send(());
            let _ = worker.done.await;
        }
        // Subscribe first on enable and unsubscribe first on disable. Only app-dev and macOS
        // agents query or receive activation replies; other nodes ignore this notification.
        nats.publish(
            orbit_ai_forwarder::activation_changed(host.subject_prefix()),
            Bytes::new(),
        )
        .await
        .map_err(|_| forwarding_unavailable())
    }

    /// Answers over the message bus as the records are now, and tells the nodes there.
    async fn switch(&self, host: &dyn Host) -> HostResult<()> {
        let switching = self.switching.lock().await;
        let enabled = host.extension_enabled(crate::SLUG).await? && configured(host).await?;
        self.models_enabled.store(enabled, Ordering::Release);
        self.answer_nodes().await?;
        drop(switching);
        host.notify(None, Notice::ModelAccess).await;
        Ok(())
    }

    /// Answers over the message bus from now on. A handler takes the place of the one before, so it stays one. It finds the
    /// Hub anew each time: the Hub holds it, not the other way around.
    async fn answer_nodes(&self) -> HostResult<()> {
        let state = laravel::resolve::<AppState>()
            .await
            .map_err(|_| forwarding_unavailable())?;
        let failed = |error: Refusal| Failure::Failed(error.code.to_owned());
        let enabled = Arc::clone(&self.models_enabled);
        state.asks.on(ask::MODEL_CREDENTIAL, move |node, payload| {
            let scope = CredentialScope::now(&enabled);
            async move {
                let host = crate::host().await.map_err(failed)?;
                Ok::<_, Failure>(credential_decision(&*host, &node, &payload, scope).await)
            }
        });
        let enabled = Arc::clone(&self.models_enabled);
        state.asks.on_bytes(ask::MODEL_FORWARDING, move |node, _| {
            let enabled = enabled.load(Ordering::Acquire);
            async move {
                let host = crate::host().await.map_err(failed)?;
                if enabled && hears_activation(&*host, &node).await.map_err(failed)? {
                    return Ok::<_, Failure>(Bytes::new());
                }
                let why = "model forwarding is not active for the node";
                Err(asks::Refusal::new(asks::DENIED, why).into())
            }
        });
        Ok(())
    }
}

pub(crate) async fn configured(host: &dyn Host) -> HostResult<bool> {
    Ok(host
        .database()?
        .query("SELECT 1 FROM ai_router_setups WHERE id = 1 AND client_key IS NOT NULL")
        .select_one()
        .await
        .map_err(crate::lifecycle::database_error)?
        .is_some())
}

// Linux annotations use the same issued credentials even when there is no
// model configuration. Keep the responder independent of the model worker.
async fn start_credentials(
    host: Inject<dyn Host>,
    nats: &async_nats::Client,
    models_enabled: Arc<AtomicBool>,
) -> HostResult<()> {
    use laravel::context::Context;
    use laravel_core::context::Internals as _;
    let credentials = NodeRequests::subscribe(
        nats,
        orbit_ai_forwarder::credential_subject(host.subject_prefix(), "*"),
    )
    .await
    .map_err(|_| forwarding_unavailable())?;
    // SUB is queued before the activation notification on the same client.
    // Waiting for a flush here would block the extension switch indefinitely
    // while the broker is offline, even with no model configuration.
    let shutting_down = Context::current()
        .ok_or_else(forwarding_unavailable)?
        .shutdown();
    laravel::task::background(async move {
        serve_credentials(&*host, credentials, models_enabled, shutting_down).await;
        Ok(())
    })
    .map_err(|_| forwarding_unavailable())?;
    Ok(())
}

/// Answers the nodes until the Hub stops, and finishes the answers it started.
async fn serve_credentials(
    host: &dyn Host,
    mut requests: NodeRequests,
    models_enabled: Arc<AtomicBool>,
    stop: impl Future<Output = ()>,
) {
    let stopped = AtomicBool::new(false);
    let stop = async {
        stop.await;
        stopped.store(true, Ordering::Release);
    };
    requests
        .serve_until(64, stop, |request| {
            answer_credential(host, request, CredentialScope::now(&models_enabled))
        })
        .await;
    if !stopped.load(Ordering::Acquire) {
        orbit_hub_core::ready::fail(
            "AI Router credential subscription",
            "the subscription ended",
        );
    }
}

async fn start_responder(host: Inject<dyn Host>, nats: &async_nats::Client) -> HostResult<Worker> {
    use laravel::context::Context;
    use laravel_core::context::Internals as _;

    let mut activation = NodeRequests::subscribe(
        nats,
        orbit_ai_forwarder::activation_subject(host.subject_prefix(), "*"),
    )
    .await
    .map_err(|_| forwarding_unavailable())?;
    nats.flush().await.map_err(|_| forwarding_unavailable())?;
    let nats = nats.clone();
    let shutting_down = Context::current()
        .ok_or_else(forwarding_unavailable)?
        .shutdown();
    let (stop, mut cancel) = tokio::sync::oneshot::channel();
    let (finished, done) = tokio::sync::oneshot::channel();
    laravel::task::background(async move {
        let serve = activation.serve(1, |request| answer_activation(&*host, request));
        tokio::select! {
            biased;
            _ = &mut cancel => (),
            () = shutting_down => (),
            // A required responder: without it nodes stop forwarding models while the Hub stays up.
            () = serve => orbit_hub_core::ready::fail(
                "AI Router activation subscription",
                "the subscription ended",
            ),
        }
        let _ = activation.unsubscribe().await;
        let _ = nats.flush().await;
        let _ = finished.send(());
        Ok(())
    })
    .map_err(|_| forwarding_unavailable())?;
    Ok(Worker { stop, done })
}

#[derive(Clone, Copy)]
pub(super) enum CredentialScope {
    LinuxOnly,
    All,
}

impl CredentialScope {
    /// Whom the Hub gives credentials while it serves models, or does not.
    fn now(models_enabled: &AtomicBool) -> Self {
        if models_enabled.load(Ordering::Acquire) {
            Self::All
        } else {
            Self::LinuxOnly
        }
    }
}

async fn answer_credential(
    host: &dyn Host,
    request: NodeRequest,
    scope: CredentialScope,
) -> HostResult<()> {
    let decision = credential_decision(host, &request.node, &request.payload, scope).await;
    request
        .reply
        .json(&decision)
        .await
        .map_err(|_| forwarding_unavailable())
}

/// Answers the credential request on an authenticated node's subject.
pub(super) async fn credential_decision(
    host: &dyn Host,
    node: &str,
    payload: &[u8],
    scope: CredentialScope,
) -> CredentialDecision {
    let result = match host.node(node).await {
        Ok(Some(facts))
            if facts.platform == "macos" && matches!(scope, CredentialScope::LinuxOnly) =>
        {
            Ok(CredentialDecision::Unavailable)
        }
        Ok(Some(facts)) => match admitted_request(&facts, payload) {
            Some(CredentialRequest::Fetch { instance_id }) => {
                InstanceCredentials::fetch(host, node, instance_id).await
            }
            Some(CredentialRequest::Verify { credential }) => {
                InstanceCredentials::verify(host, node, &credential).await
            }
            _ => Ok(CredentialDecision::InstanceDenied),
        },
        Ok(None) => Ok(CredentialDecision::InstanceDenied),
        Err(error) => Err(error),
    };
    result.unwrap_or_else(|error| {
        tracing::warn!(code = error.code, "AI Router credential unavailable");
        CredentialDecision::Unavailable
    })
}

fn admitted_request(node: &NodeFacts, payload: &[u8]) -> Option<CredentialRequest> {
    if !receives_credentials(node) {
        return None;
    }
    match serde_json::from_slice(payload).ok()? {
        request @ CredentialRequest::Fetch { instance_id } if instance_id > 0 => Some(request),
        request @ CredentialRequest::Verify { .. } => Some(request),
        _ => None,
    }
}

pub(crate) fn linux_app_dev(node: &NodeFacts) -> bool {
    node.platform == "linux" && node.roles.iter().any(|role| role == "app-dev")
}

fn receives_credentials(node: &NodeFacts) -> bool {
    linux_app_dev(node) || (node.platform == "macos" && node.task_vm_count > 0)
}

/// An answer is the whole message: the node forwards models while anybody answers it.
async fn answer_activation(host: &dyn Host, request: NodeRequest) -> HostResult<()> {
    if !hears_activation(host, &request.node).await? {
        return Ok(());
    }
    request
        .reply
        .bytes(Bytes::new())
        .await
        .map_err(|_| forwarding_unavailable())
}

/// Whether `node` is one that forwards models while the Hub serves them.
async fn hears_activation(host: &dyn Host, node: &str) -> HostResult<bool> {
    let facts = host.node(node).await?;
    Ok(facts.is_some_and(|node| forwards_models(&node)))
}

/// App-dev nodes and macOS task runners forward the model requests of their Instances.
/// A macOS node cannot hold the Linux-only `app-dev` role, so its platform admits it.
pub(crate) fn forwards_models(node: &NodeFacts) -> bool {
    node.platform == "macos" || node.roles.iter().any(|role| role == "app-dev")
}

fn forwarding_unavailable() -> Refusal {
    Refusal::new(
        503,
        "ai_router.forwarding_unavailable",
        "The Hub cannot tell the nodes about AI Router model forwarding.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(platform: &str, roles: &[&str]) -> NodeFacts {
        NodeFacts {
            id: "node-id".into(),
            name: "node".into(),
            platform: platform.into(),
            online: true,
            private_address: None,
            wireguard_peer: true,
            wireguard_address: None,
            serves_routes: false,
            roles: roles.iter().map(|role| (*role).into()).collect(),
            vm_templates: Vec::new(),
            running_vm_templates: Vec::new(),
            ready_templates: None,
            task_priority: 0,
            task_vm_count: 0,
            max_concurrent_vms: 2,
            task_instances: None,
            task_slots: None,
        }
    }

    #[test]
    fn app_dev_and_macos_nodes_hear_that_forwarding_is_active() {
        assert!(forwards_models(&node("linux", &["app-dev"])));
        assert!(forwards_models(&node("macos", &[])));
        assert!(!forwards_models(&node("linux", &[])));
        assert!(!forwards_models(&node("linux", &["database"])));
        assert!(!forwards_models(&node("ipados", &[])));
    }

    #[test]
    fn mac_credential_linux_unchanged() {
        assert!(receives_credentials(&node("linux", &["app-dev"])));
        assert!(!receives_credentials(&node("macos", &[])));
        assert!(!receives_credentials(&node("macos", &["app-dev"])));
        assert!(!receives_credentials(&node("linux", &["app-prod"])));
    }

    fn mac_task_node() -> NodeFacts {
        NodeFacts {
            task_vm_count: 1,
            ..node("macos", &[])
        }
    }

    #[test]
    fn mac_credential_macos_task_node_fetches() {
        let payload = br#"{"request":"fetch","instance_id":42}"#;
        assert!(matches!(
            admitted_request(&mac_task_node(), payload),
            Some(CredentialRequest::Fetch { instance_id: 42 })
        ));
    }

    #[test]
    fn mac_credential_macos_task_node_verifies() {
        let payload = serde_json::to_vec(&CredentialRequest::Verify {
            credential: orbit_ai_forwarder::InstanceCredential::new(format!(
                "instance-42.{}",
                "A".repeat(43)
            )),
        })
        .unwrap();
        assert!(matches!(admitted_request(&mac_task_node(), &payload),
            Some(CredentialRequest::Verify { credential }) if credential.instance_id() == Some(42)));
    }

    #[test]
    fn mac_credential_macos_without_task_vms_refused() {
        let mac = node("macos", &["app-dev"]);
        assert!(admitted_request(&mac, br#"{"request":"fetch","instance_id":42}"#).is_none());
    }
}
