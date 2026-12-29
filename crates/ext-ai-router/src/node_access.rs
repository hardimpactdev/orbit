//! What each node needs to send model requests straight to the AI router, kept equal to the Hub's record: the router with
//! the node's own key, and the digests of its Instances' active credentials ([`orbit_ai_forwarder::Access`]).
//!
//! A node asks for its complete state when it connects and when the Hub announces a change for every node. Between those,
//! each change goes to the one node it concerns, and only when it is one. Over the message bus it hears only that something
//! changed, and asks for its complete state again. States and updates of all nodes share one
//! sequence: a state is read and sent inside it, and a change is recorded before its update takes a place, so a node that
//! applies them in order ends with the record.
//!
//! A state also names the Hub's own address, for the annotation and device requests a node forwards.

use std::collections::{BTreeMap, BTreeSet};

use async_nats::Client;
use axum::body::Bytes;
use laravel::container::Inject;
use orbit_ai_forwarder::{
    AccessChange, AccessState, AccessUpdate, AccessVersion, HeldCredential, SealedRouter,
    access_changed, access_subject, access_updates,
};
use orbit_extension::{Host, HostResult, NodeExposure, NodeFacts, Notice, Refusal};
use orbit_hub_core::AppState;
use orbit_hub_core::asks::Failure;
use orbit_hub_core::node_requests::{NodeRequest, NodeRequests};
use orbit_proto::ask;
use tokio::sync::{Mutex, OnceCell};
use uuid::Uuid;

use crate::{
    collector::{router_endpoint, router_origin},
    credentials::{InstanceCredentials, lock_key},
    forwarding::{configured, forwards_models, linux_app_dev},
    lifecycle::database_error,
    router_keys::{self, Settled},
};

/// This Hub application's one sequence of states and updates for its nodes.
#[derive(Debug)]
pub(crate) struct NodeAccess {
    hub: Uuid,
    sent: Mutex<Sent>,
    responder: OnceCell<()>,
}

/// The place of the last message, and which node holds what. Its lock orders the messages.
#[derive(Debug, Default)]
struct Sent {
    revision: u64,
    /// The node that last heard of each Instance's credential, or that the Instance never got one.
    told: BTreeMap<i64, String>,
    /// What every node was last asked to fetch its state for. None before the first time, and once a node got a state for
    /// something else: another change can bring the announced one back, and that node would keep what it got.
    announced: Option<Fleet>,
}

/// What the states of all nodes have in common.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fleet {
    /// The AI router, while the Hub serves models.
    router: Option<String>,
}

impl Fleet {
    async fn read(host: &dyn Host) -> HostResult<Self> {
        if !serves_models(host).await? {
            return Ok(Self { router: None });
        }
        // Without the keys beside it: a setup the Hub cannot decrypt leaves the nodes what they have.
        let row = host
            .database()?
            .query("SELECT router_url FROM ai_router_setups WHERE id = 1")
            .select_one()
            .await
            .map_err(database_error)?;
        let url: Option<String> = row
            .map(|row| row.try_get(0))
            .transpose()
            .map_err(database_error)?;
        Ok(Self {
            router: url.map(|url| router_origin(&url).to_owned()),
        })
    }
}

impl Sent {
    /// What a node gets its state for now.
    async fn fleet(&mut self, host: &dyn Host) -> HostResult<Fleet> {
        let fleet = Fleet::read(host).await?;
        self.announced.take_if(|announced| *announced != fleet);
        Ok(fleet)
    }
}

impl Default for NodeAccess {
    fn default() -> Self {
        Self {
            hub: Uuid::new_v4(),
            sent: Mutex::default(),
            responder: OnceCell::new(),
        }
    }
}

impl NodeAccess {
    /// The application's sequence. None where the extension's services are not registered: such an application has no nodes
    /// to tell.
    async fn current() -> Option<Inject<Self>> {
        laravel::resolve::<Self>().await.ok()
    }

    fn advance(&self, sent: &mut Sent) -> AccessVersion {
        sent.revision += 1;
        AccessVersion {
            hub: self.hub,
            revision: sent.revision,
        }
    }

    /// Sends the next update of the sequence, which the caller holds. A node that misses it lost its connection, and starts
    /// from the complete state again.
    async fn send(&self, host: &dyn Host, sent: &mut Sent, node: &str, change: AccessChange) {
        let update = AccessUpdate {
            version: self.advance(sent),
            change,
        };
        let published = async {
            let payload = serde_json::to_vec(&update).map_err(|_| unavailable())?;
            let nats = host.nats()?;
            host.notify(Some(node), Notice::ModelAccess).await;
            // An agent that is moving to the node's identity asks for the complete state when it is back.
            let Some(token) = orbit_hub_core::db::node_wire::token(node)
                .await
                .map_err(database_error)?
            else {
                return Ok(());
            };
            nats.publish(
                access_updates(host.subject_prefix(), &token),
                payload.into(),
            )
            .await
            .map_err(|_| unavailable())
        };
        if let Err(error) = published.await {
            tracing::warn!(node, code = error.code, "model access update not sent");
        }
    }

    /// Serves the nodes from now on, whatever the extension's switch says: a node then hears that it is off.
    pub(crate) async fn start(this: &Inject<Self>, host: &Inject<dyn Host>) -> HostResult<()> {
        this.responder
            .get_or_try_init(|| async {
                let nats = host.nats()?;
                answer_nodes().await?;
                serve(this.clone(), host.clone(), &nats).await
            })
            .await
            .copied()
    }

    /// The complete state of `node` as recorded now, handed to `deliver` inside the sequence.
    async fn state<T>(
        &self,
        host: &dyn Host,
        node: &str,
        deliver: impl AsyncFnOnce(AccessState) -> HostResult<T>,
    ) -> HostResult<T> {
        let mut sent = self.sent.lock().await;
        let mut state = AccessState {
            version: self.advance(&mut sent),
            origin: host.node_http_address(),
            router: None,
            router_pending: false,
            credentials: BTreeMap::new(),
            unissued: BTreeMap::new(),
            instances: BTreeSet::new(),
        };
        if let Some(facts) = host.node(node).await? {
            InstanceCredentials::on_node(&facts, &mut state).await?;
            if sent.fleet(host).await?.router.is_some() && holds_key(&facts) {
                state.router = router(host, node).await?;
                state.router_pending = state.router.is_none();
            }
        }
        sent.told.retain(|_, told| told != node);
        for id in state.credentials.keys().chain(state.unissued.keys()) {
            sent.told.insert(*id, node.to_owned());
        }
        deliver(state).await
    }

    /// Sends `node` its router and key as recorded now. It reads them and the switch inside the sequence, so a router the
    /// Hub gives up meanwhile never arrives after its successor, and none arrives after the state of a disabled extension.
    async fn push_router(&self, host: &dyn Host, node: &str) -> HostResult<()> {
        let mut sent = self.sent.lock().await;
        if sent.fleet(host).await?.router.is_some()
            && let Some(router) = router(host, node).await?
        {
            self.send(host, &mut sent, node, AccessChange::Router { router })
                .await;
        }
        Ok(())
    }

    /// Tells the nodes whose keys changed. One can have stopped asking for its key.
    async fn deliver(&self, host: &dyn Host, settled: Settled) -> HostResult<()> {
        for node in settled.retired {
            self.resync(host, &node).await;
        }
        for node in settled.accepted {
            self.push_router(host, &node).await?;
        }
        Ok(())
    }

    /// Has every node fetch its complete state again, when the AI router or whether the Hub serves models changed since the
    /// last time, and the first time in this Hub process. Anything else goes to the nodes it concerns.
    async fn announce(&self, host: &dyn Host) -> HostResult<()> {
        let mut sent = self.sent.lock().await;
        let fleet = Fleet::read(host).await?;
        if sent.announced.as_ref() == Some(&fleet) {
            return Ok(());
        }
        sent.announced = None;
        let nats = host.nats()?;
        host.notify(None, Notice::ModelAccess).await;
        nats.publish(access_changed(host.subject_prefix()), Bytes::new())
            .await
            .map_err(|_| unavailable())?;
        sent.announced = Some(fleet);
        Ok(())
    }

    /// Has `node` ask for its complete state again.
    async fn resync(&self, host: &dyn Host, node: &str) {
        let mut sent = self.sent.lock().await;
        self.send(host, &mut sent, node, AccessChange::Resync).await;
    }
}

/// Whether the Hub just made a credential, or had it on record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Issue {
    New,
    Recorded,
}

/// Tells `node` the Instance's credential, when it is new or the node has not heard of it: an Instance can have moved
/// there. The node it moved from no longer serves it.
pub(crate) async fn issued(
    host: &dyn Host,
    node: &str,
    instance_id: i64,
    credential: HeldCredential,
    issue: Issue,
) {
    let Some(access) = NodeAccess::current().await else {
        return;
    };
    let mut sent = access.sent.lock().await;
    let before = sent.told.insert(instance_id, node.to_owned());
    if issue == Issue::Recorded && before.as_deref() == Some(node) {
        return;
    }
    if let Some(before) = before.filter(|before| before != node) {
        let gone = AccessChange::Revoked { instance_id };
        access.send(host, &mut sent, &before, gone).await;
    }
    let change = AccessChange::Issued {
        instance_id,
        credential,
    };
    access.send(host, &mut sent, node, change).await;
}

/// Tells the node that holds the Instance's credential that it ended. Any other node learns nothing new: what it asks for
/// next has the record as it is then.
pub(crate) async fn revoked(host: &dyn Host, instance_id: i64) {
    let Some(access) = NodeAccess::current().await else {
        return;
    };
    let mut sent = access.sent.lock().await;
    if let Some(node) = sent.told.remove(&instance_id) {
        access
            .send(
                host,
                &mut sent,
                &node,
                AccessChange::Revoked { instance_id },
            )
            .await;
    }
}

/// Ends the Instance's access on its node once its destroy is recorded, long before the node hears of the destroy itself.
/// When the destroy failed or was cancelled, the node fetches its state again, which lists what the record admits then.
pub(crate) async fn removal_changed(host: &dyn Host, instance_id: i64) -> HostResult<()> {
    let Some(access) = NodeAccess::current().await else {
        return Ok(());
    };
    // A fetch that found the Instance alive finishes first, so its credential never reaches the node after this.
    let _lock = host.lock(crate::SLUG, &lock_key(instance_id)).await?;
    let mut sent = access.sent.lock().await;
    let Some(instance) = host.instance(instance_id).await? else {
        return Ok(());
    };
    if instance.status != "destroying" {
        access
            .send(host, &mut sent, &instance.node, AccessChange::Resync)
            .await;
        return Ok(());
    }
    // A node this Hub process has not told yet can hold it from the previous one. It then fetches its state.
    let told = sent.told.remove(&instance_id);
    for node in BTreeSet::from_iter(told.into_iter().chain([instance.node])) {
        access
            .send(
                host,
                &mut sent,
                &node,
                AccessChange::Revoked { instance_id },
            )
            .await;
    }
    Ok(())
}

/// Serves the nodes and has each fetch its state when it changed for all of them ([`NodeAccess::announce`]), then brings the router's node keys up to date in the background: the
/// router can take seconds to answer, or be away, and nothing waits for it.
pub(crate) async fn reconcile(
    access: &Inject<NodeAccess>,
    host: &Inject<dyn Host>,
) -> HostResult<()> {
    NodeAccess::start(access, host).await?;
    access.announce(&**host).await?;
    refresh_keys(access.clone(), host.clone());
    Ok(())
}

/// [`reconcile_keys`] in the background.
pub(crate) fn refresh_keys(access: Inject<NodeAccess>, host: Inject<dyn Host>) {
    laravel::task::spawn(async move {
        if let Err(error) = reconcile_keys(&access, &*host).await {
            tracing::warn!(code = error.code, "AI Router node keys not up to date");
        }
    });
}

/// Brings the router's node keys up to date ([`router_keys::reconcile`]), tells the nodes whose key changed, and then ends
/// the keys at routers the Hub left ([`router_keys::end_left`]). Neither router waits for the other to answer.
pub(crate) async fn reconcile_keys(access: &NodeAccess, host: &dyn Host) -> HostResult<()> {
    let present = async {
        let settled = router_keys::reconcile(host).await?;
        access.deliver(host, settled).await
    }
    .await;
    present.and(router_keys::end_left(host).await)
}

/// Has `node` ask again when it started or stopped running Instances: its last state is from before that.
pub(crate) async fn converged(access: &NodeAccess, host: &dyn Host, node: &str) -> HostResult<()> {
    if !serves_models(host).await? {
        return Ok(());
    }
    let holds = host.node(node).await?.as_ref().is_some_and(holds_key);
    if holds != router_keys::registered(host, node).await?.is_some() {
        access.resync(host, node).await;
    }
    Ok(())
}

async fn serve(
    access: Inject<NodeAccess>,
    host: Inject<dyn Host>,
    nats: &Client,
) -> HostResult<()> {
    use laravel::context::Context;
    use laravel_core::context::Internals as _;

    let mut states = NodeRequests::subscribe(nats, access_subject(host.subject_prefix(), "*"))
        .await
        .map_err(|_| unavailable())?;
    // SUB is queued before the announcement on the same client. Waiting for a flush here would block the extension
    // switch indefinitely while the broker is offline.
    let shutting_down = Context::current().ok_or_else(unavailable)?.shutdown();
    laravel::task::background(async move {
        tokio::select! {
            biased;
            () = shutting_down => (),
            () = states.serve(64, |request| answer(&access, &*host, request)) =>
                orbit_hub_core::ready::fail("AI Router node access subscription", "the subscription ended"),
        }
        Ok(())
    })
    .map_err(|_| unavailable())
}

/// Answers over the message bus from now on. A node there gets its state from the same sequence. The handler finds the Hub
/// anew each time: the Hub holds it, not the other way around.
async fn answer_nodes() -> HostResult<()> {
    let state = laravel::resolve::<AppState>()
        .await
        .map_err(|_| unavailable())?;
    state.asks.on(ask::MODEL_ACCESS, async |node: String, _| {
        let answered = async {
            let (access, host) = (crate::node_access().await?, crate::host().await?);
            let state = access.state(&*host, &node, async |state| Ok(state)).await?;
            Ok::<_, Refusal>((access, host, state))
        };
        let (access, host, state) = answered
            .await
            .map_err(|error| Failure::Failed(error.code.to_owned()))?;
        if state.router_pending {
            laravel::task::spawn(async move {
                if let Err(error) = settle_key(&access, &*host, &node).await {
                    tracing::warn!(%node, code = error.code, "the node's AI router key is not ready");
                }
            });
        }
        Ok::<_, Failure>(state)
    });
    Ok(())
}

async fn answer(access: &NodeAccess, host: &dyn Host, request: NodeRequest) -> HostResult<()> {
    let NodeRequest { node, reply, .. } = request;
    let pending = access
        .state(host, &node, async |state| {
            reply.json(&state).await.map_err(|_| unavailable())?;
            Ok(state.router_pending)
        })
        .await?;
    if pending {
        settle_key(access, host, &node).await?;
    }
    Ok(())
}

/// Gets `node` the router key that its state said is pending. The router can take seconds to answer, or be away. The node has
/// everything else by now, and asks again.
async fn settle_key(access: &NodeAccess, host: &dyn Host, node: &str) -> HostResult<()> {
    let settled = router_keys::ensure(host, node).await?;
    access.deliver(host, settled).await
}

/// The complete state of `node`, as one that asks now receives it.
#[cfg(feature = "test-fixtures")]
pub(crate) async fn current_state(host: &dyn Host, node: &str) -> HostResult<AccessState> {
    let access = NodeAccess::current().await.ok_or_else(unavailable)?;
    access.state(host, node, async |state| Ok(state)).await
}

/// The node's router, with its key sealed to the node as every secret the Hub sends to one.
async fn router(host: &dyn Host, node: &str) -> HostResult<Option<SealedRouter>> {
    let Some(router) = router_keys::registered(host, node).await? else {
        return Ok(None);
    };
    let sealed_key = orbit_proto::seal::seal(&router.recipient, router.key.expose().as_bytes())
        .map_err(|_| unavailable())?;
    Ok(Some(SealedRouter {
        url: router.url,
        sealed_key,
    }))
}

/// Whether the fleet serves models: the extension is on and set up.
async fn serves_models(host: &dyn Host) -> HostResult<bool> {
    Ok(host.extension_enabled(crate::SLUG).await? && configured(host).await?)
}

/// Whether `node` gets a router key: a Linux `app-dev` node, or a Mac. A Mac has its key before its first task clone, so it
/// reports whether it is ready without one.
pub(crate) fn holds_key(node: &NodeFacts) -> bool {
    linux_app_dev(node) || node.platform == "macos"
}

/// The router's port, for the Hub, which collects from it, and for the nodes that send model requests there: none before the
/// setup has a client key. The keys beside the URL are never read.
pub(crate) async fn exposures(
    host: &dyn Host,
    nodes: &[NodeFacts],
) -> HostResult<Vec<NodeExposure>> {
    let row = host
        .database()?
        .query("SELECT router_url, client_key IS NOT NULL FROM ai_router_setups WHERE id = 1")
        .select_one()
        .await
        .map_err(database_error)?;
    let Some(row) = row else {
        return Ok(Vec::new());
    };
    let url: String = row.try_get(0).map_err(database_error)?;
    let serves_models: bool = row.try_get(1).map_err(database_error)?;
    let senders = if serves_models { nodes } else { &[] };
    Ok(exposure(&url, senders).into_iter().collect())
}

fn exposure(url: &str, nodes: &[NodeFacts]) -> Option<NodeExposure> {
    let (node, port) = router_endpoint(url)?;
    Some(NodeExposure {
        node,
        service: crate::SLUG,
        port,
        consumers: nodes
            .iter()
            .filter(|sender| forwards_models(sender))
            .map(|sender| sender.name.clone())
            .collect(),
        hub: true,
    })
}

fn unavailable() -> Refusal {
    Refusal::new(
        503,
        "ai_router.node_access_unavailable",
        "The nodes' AI Router access could not be read or sent.",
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
    fn the_router_port_opens_to_the_nodes_that_forward_models_and_the_hub() {
        let named = |name: &str, platform: &str, roles: &[&str]| {
            let mut node = node(platform, roles);
            node.name = name.into();
            node
        };
        let nodes = [
            named("router", "linux", &["app-prod"]),
            named("dev", "linux", &["app-dev"]),
            named("mac", "macos", &[]),
        ];
        let open = |node: &str, port| {
            Some(NodeExposure {
                node: node.into(),
                service: "ai-router",
                port,
                consumers: vec!["dev".into(), "mac".into()],
                hub: true,
            })
        };
        // Only the host and the port of the URL. The Hub finds the node there.
        for (url, expected) in [
            ("http://10.44.0.9:8317", open("10.44.0.9", 8317)),
            (
                "http://Router.fleet.test:8317/v8/management",
                open("router.fleet.test.", 8317),
            ),
            ("https://ai.example.test", open("ai.example.test.", 443)),
            // Not the name of a node.
            ("http://router:8317", open("router.", 8317)),
            ("http://[2001:db8::9]:8317", None),
        ] {
            assert_eq!(exposure(url, &nodes), expected, "{url}");
        }
    }

    #[test]
    fn only_nodes_that_forward_models_get_a_router_key() {
        assert!(holds_key(&node("linux", &["app-dev"])));
        assert!(holds_key(&node("macos", &[])));
        for other in [
            node("linux", &["app-prod"]),
            node("linux", &["database"]),
            node("linux", &[]),
            node("ipados", &[]),
        ] {
            assert!(!holds_key(&other), "{other:?}");
        }
    }
}
