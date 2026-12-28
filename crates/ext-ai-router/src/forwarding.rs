//! What the Hub answers a node's agent about model forwarding: whether it is active, and the Instance credentials. The
//! nodes send model requests to the AI router themselves ([`crate::node_access`]).
//!
//! Agents of the previous release also ask for guards before each model request. The Hub restricts no Instance any more,
//! so [`GuardResponder`] answers them an empty policy and `Allow`, until no such agent is left.
//!
//! The node's bootstrap snapshot reports `hub_credentials` when the Hub answers Fetch and Verify
//! for it. A Mac keeps seed placeholders until this fact is true. Eligibility comes from a recorded
//! `VMPal` task clone, since even Macs without VMs have a concurrency limit. The snapshot is advisory.
//! A Mac should request a fresh snapshot at VM provisioning, since the first clone can arrive
//! after the forwarder starts. Each request rechecks the authenticated node and the Instance, including after teardown.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use axum::body::Bytes;
use laravel::container::Inject;
use orbit_ai_forwarder::{CredentialDecision, CredentialRequest, Guards, Snapshot};
use orbit_extension::{Host, HostResult, NodeFacts, Refusal};
use orbit_hub_core::node_requests::{NodeRequest, NodeRequests};

use crate::credentials::InstanceCredentials;

/// Subscriptions for forwarding activation, and for the guard snapshots and checks of agents of the previous release.
#[derive(Default)]
pub(crate) struct GuardResponder {
    worker: tokio::sync::Mutex<Option<Worker>>,
    credentials: tokio::sync::OnceCell<()>,
    models_enabled: Arc<AtomicBool>,
}

struct Worker {
    stop: tokio::sync::oneshot::Sender<()>,
    done: tokio::sync::oneshot::Receiver<()>,
}

impl GuardResponder {
    pub(crate) async fn reconcile(&self, host: Inject<dyn Host>) -> HostResult<()> {
        let mut worker = self.worker.lock().await;
        let enabled = host.extension_enabled(crate::SLUG).await? && configured(&*host).await?;
        let nats = host.nats()?;
        self.models_enabled.store(enabled, Ordering::Release);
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
        .map_err(|_| guard_unavailable())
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
    .map_err(|_| guard_unavailable())?;
    // SUB is queued before the activation notification on the same client.
    // Waiting for a flush here would block the extension switch indefinitely
    // while the broker is offline, even with no model configuration.
    let shutting_down = Context::current().ok_or_else(guard_unavailable)?.shutdown();
    laravel::task::background(async move {
        serve_credentials(&*host, credentials, models_enabled, shutting_down).await;
        Ok(())
    })
    .map_err(|_| guard_unavailable())?;
    Ok(())
}

/// Answers the nodes until the Hub stops. The last answer is recorded before the records are handed back
/// ([`InstanceCredentials::hand_back`]), and none follows.
pub(crate) async fn serve_credentials(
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
            let scope = if models_enabled.load(Ordering::Acquire) {
                CredentialScope::All
            } else {
                CredentialScope::LinuxOnly
            };
            answer_credential(host, request, scope)
        })
        .await;
    if !stopped.load(Ordering::Acquire) {
        orbit_hub_core::ready::fail(
            "AI Router credential subscription",
            "the subscription ended",
        );
    }
    if let Err(error) = InstanceCredentials::hand_back(host).await {
        tracing::error!(
            code = error.code,
            "a Hub of the previous release will refuse the turns of tasks this one started"
        );
    }
}

async fn start_responder(host: Inject<dyn Host>, nats: &async_nats::Client) -> HostResult<Worker> {
    use laravel::context::Context;
    use laravel_core::context::Internals as _;
    use orbit_ai_forwarder::{
        GuardStore, activation_subject, snapshot_subject, task_guard_subject,
    };

    let prefix = host.subject_prefix();
    let store = GuardStore::open(nats.clone(), prefix)
        .await
        .map_err(|_| guard_unavailable())?;
    let mut guards = NodeRequests::subscribe(nats, snapshot_subject(prefix, "*"))
        .await
        .map_err(|_| guard_unavailable())?;
    let mut activation = NodeRequests::subscribe(nats, activation_subject(prefix, "*"))
        .await
        .map_err(|_| guard_unavailable())?;
    let mut tasks = NodeRequests::subscribe(nats, task_guard_subject(prefix, "*"))
        .await
        .map_err(|_| guard_unavailable())?;
    nats.flush().await.map_err(|_| guard_unavailable())?;
    let nats = nats.clone();
    let shutting_down = Context::current().ok_or_else(guard_unavailable)?.shutdown();
    let (stop, mut cancel) = tokio::sync::oneshot::channel();
    let (finished, done) = tokio::sync::oneshot::channel();
    laravel::task::background(async move {
        let serve = async {
            loop {
                let (request, store) = tokio::select! {
                    request = guards.next() => (request, Some(&store)),
                    request = activation.next() => (request, None),
                };
                let Some(request) = request else { break };
                if let Err(error) = answer(&*host, request, store).await {
                    tracing::warn!(code = error.code, "AI Router node request failed");
                }
            }
        };
        let task_admissions = tasks.serve(64, |request| answer_task(&*host, request));
        tokio::select! {
            biased;
            _ = &mut cancel => (),
            () = shutting_down => (),
            // A required responder: without it nodes lose their guards while the Hub stays up.
            () = serve => orbit_hub_core::ready::fail(
                "AI Router guard subscriptions",
                "the subscription ended",
            ),
            () = task_admissions => orbit_hub_core::ready::fail(
                "AI Router task guard subscription",
                "the subscription ended",
            ),
        }
        let _ = guards.unsubscribe().await;
        let _ = activation.unsubscribe().await;
        let _ = tasks.unsubscribe().await;
        let _ = nats.flush().await;
        let _ = finished.send(());
        Ok(())
    })
    .map_err(|_| guard_unavailable())?;
    Ok(Worker { stop, done })
}

async fn answer_task(host: &dyn Host, request: NodeRequest) -> HostResult<()> {
    use orbit_ai_forwarder::{TaskGuardDecision, TaskGuardRequest};

    let decision = match serde_json::from_slice::<TaskGuardRequest>(&request.payload) {
        Ok(input) if input.instance_id > 0 => {
            match crate::task_guard::check(host, &request.node, input.instance_id).await {
                Ok(decision) => decision,
                Err(error) => {
                    tracing::warn!(code = error.code, "AI Router task guard unavailable");
                    TaskGuardDecision::Unavailable
                }
            }
        }
        _ => TaskGuardDecision::InstanceDenied,
    };
    request
        .reply
        .json(&decision)
        .await
        .map_err(|_| guard_unavailable())
}

#[derive(Clone, Copy)]
pub(super) enum CredentialScope {
    LinuxOnly,
    All,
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
        .map_err(|_| guard_unavailable())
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

fn bootstrap(node: &NodeFacts, origin: Option<std::net::SocketAddr>, guards: Guards) -> Snapshot {
    Snapshot {
        hub_credentials: receives_credentials(node),
        origin,
        guards,
    }
}

async fn answer(
    host: &dyn Host,
    request: NodeRequest,
    store: Option<&orbit_ai_forwarder::GuardStore>,
) -> HostResult<()> {
    let Some(node) = host.node(&request.node).await?.filter(receives_guards) else {
        return Ok(());
    };
    if let Some(store) = store {
        let guards = store
            .snapshot(&request.node)
            .await
            .map_err(|_| guard_unavailable())?;
        request
            .reply
            .json(&bootstrap(&node, host.node_http_address(), guards))
            .await
    } else {
        request.reply.bytes(Bytes::new()).await
    }
    .map_err(|_| guard_unavailable())
}

/// App-dev nodes and macOS task runners run `orbit-ai-forwarder` for their task Instances.
/// A macOS node cannot hold the Linux-only `app-dev` role, so its platform admits it.
fn receives_guards(node: &NodeFacts) -> bool {
    node.platform == "macos" || node.roles.iter().any(|role| role == "app-dev")
}

fn guard_unavailable() -> Refusal {
    Refusal::new(
        503,
        "ai_router.guards_unavailable",
        "AI Router guard snapshots are unavailable.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(platform: &str, roles: &[&str]) -> NodeFacts {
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
            task_vm_count: 0,
            max_concurrent_vms: 2,
            task_instances: None,
            task_slots: None,
        }
    }

    #[test]
    fn app_dev_and_macos_nodes_receive_model_guard_snapshots() {
        assert!(receives_guards(&node("linux", &["app-dev"])));
        assert!(receives_guards(&node("macos", &[])));
        assert!(!receives_guards(&node("linux", &[])));
        assert!(!receives_guards(&node("linux", &["database"])));
        assert!(!receives_guards(&node("ipados", &[])));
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
        assert!(!bootstrap(&mac, None, Guards::default()).hub_credentials);
    }

    #[test]
    fn mac_credential_readiness_fact_reported() {
        let snapshot = bootstrap(&mac_task_node(), None, Guards::default());
        assert_eq!(
            serde_json::to_value(snapshot).unwrap()["hub_credentials"],
            true
        );
    }
}
