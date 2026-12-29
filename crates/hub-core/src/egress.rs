//! A single writer publishes committed policy and placement changes, including empty nodes.
use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    time::Duration,
};

use async_nats::jetstream::{self, kv};
use axum::body::Bytes;
use orbit_proto::{
    ask,
    egress::{self, Instance, Manifest, Request, Snapshot},
};
use tokio::sync::{mpsc, oneshot};

use crate::{
    AppState,
    asks::{Asks, Failure},
    bus_link::{Link, Notice},
    db::{self, node_wire::Wire},
    node_id::NodeId,
    node_requests::{NodeRequest, NodeRequests},
};

/// Keep membership and source lists for change detection even when their union is unchanged.
#[derive(Default, Debug, PartialEq, Eq)]
struct Policy {
    global: Vec<String>,
    projects: BTreeMap<i64, Vec<String>>,
    members: BTreeMap<u64, i64>,
}

impl Policy {
    fn snapshot(&self, revision: u64, origin: Option<SocketAddr>) -> Snapshot {
        let instances = self
            .members
            .iter()
            .map(|(&id, project)| {
                let mut seen = BTreeSet::new();
                let allow = self
                    .global
                    .iter()
                    .chain(&self.projects[project])
                    .filter(|host| seen.insert(*host))
                    .cloned()
                    .collect();
                (id, Instance { allow })
            })
            .collect();
        Snapshot {
            revision,
            origin,
            instances,
        }
    }
}

async fn inventory() -> db::Result<BTreeMap<String, Policy>> {
    // One SQLite statement sees one committed version, including both ends of a move.
    let rows = db::sql(
        "WITH placement(id, node) AS (
            SELECT id, node FROM instances
            UNION SELECT id, worker_node FROM instances WHERE worker_node IS NOT NULL
            UNION SELECT json_extract(params, '$.instance_id'), json_extract(params, '$.destination')
                FROM operations WHERE kind = 'instance.transfer' AND status = 'running'
            UNION SELECT member.value, o.node
                FROM operations o, json_each(o.params, '$.instance_ids') member
                WHERE o.kind = 'node.role_relocate' AND o.status = 'running'
                  AND json_extract(o.params, '$.role') IN ('app-dev', 'app-prod')
        )
        SELECT n.name, h.egress_allow_domains, i.id, i.project_id, p.egress_allow_domains
        FROM nodes n CROSS JOIN hub_egress h
        LEFT JOIN placement m ON m.node = n.id
        LEFT JOIN instances i ON i.id = m.id
        LEFT JOIN projects p ON p.id = i.project_id WHERE h.id = 1",
    )?
    .select()
    .await?;
    let mut nodes = BTreeMap::<String, Policy>::new();
    for row in rows {
        let policy = match nodes.entry(row.try_get(0)?) {
            std::collections::btree_map::Entry::Vacant(slot) => slot.insert(Policy {
                global: db::json(&row, 1)?,
                ..Policy::default()
            }),
            std::collections::btree_map::Entry::Occupied(slot) => slot.into_mut(),
        };
        if let Some(id) = row.try_get::<Option<i64>>(2)? {
            let project = row.try_get(3)?;
            policy.members.insert(
                id.try_into()
                    .map_err(|_| laravel::Error::msg("invalid Instance ID"))?,
                project,
            );
            if let std::collections::btree_map::Entry::Vacant(slot) = policy.projects.entry(project)
            {
                slot.insert(db::json(&row, 4)?);
            }
        }
    }
    Ok(nodes)
}

/// How many requests over the message bus wait for the publisher. A node whose request finds no room waits for it.
const WAITING: usize = 64;

/// A node's request over the message bus, on its way to the one writer.
struct BusRequest {
    node: String,
    payload: Bytes,
    reply: oneshot::Sender<anyhow::Result<Bytes>>,
}

/// The way to the publisher for what comes over the message bus.
#[derive(Clone)]
pub struct BusRequests(mpsc::Sender<BusRequest>);

impl BusRequests {
    /// The way in and its end.
    fn channel() -> (Self, mpsc::Receiver<BusRequest>) {
        let (way, end) = mpsc::channel(WAITING);
        (Self(way), end)
    }

    /// Answers the nodes over the message bus from now on, by the publisher: both transports hand out the same revisions.
    pub fn answer_nodes(self, asks: &Asks) {
        asks.on_bytes(ask::EGRESS, move |node, payload| {
            let publisher = self.0.clone();
            async move {
                let gone = || Failure::Failed("the egress publisher ended".into());
                let (reply, answer) = oneshot::channel();
                let request = BusRequest {
                    node,
                    payload,
                    reply,
                };
                publisher.send(request).await.map_err(|_| gone())?;
                Ok::<_, Failure>(answer.await.map_err(|_| gone())??)
            }
        });
    }

    /// Tests: one whose publisher is gone.
    #[cfg(any(test, feature = "test-fixtures"))]
    #[must_use]
    pub fn closed() -> Self {
        Self::channel().0
    }
}

/// Node-scoped bootstrap requests and the durable last revision for each node.
pub struct Publisher {
    requests: NodeRequests,
    bus_requests: mpsc::Receiver<BusRequest>,
    bus: BusRequests,
    store: kv::Store,
    max_payload: usize,
    /// What each node was told last, and under which token.
    previous: BTreeMap<NodeId, (String, Policy)>,
}

/// Subscribe before publishing so reconnecting nodes cannot miss the bootstrap.
///
/// # Errors
/// Returns an error when the broker cannot establish the subscription or bucket.
pub async fn start(state: &AppState) -> anyhow::Result<Publisher> {
    let requests =
        NodeRequests::subscribe(&state.nats, egress::request(&state.subject_prefix, "*")).await?;
    let store = jetstream::new(state.nats.clone())
        .create_key_value(kv::Config {
            bucket: egress::bucket(&state.subject_prefix),
            ..Default::default()
        })
        .await?;
    let (bus, bus_requests) = BusRequests::channel();
    Ok(Publisher {
        requests,
        bus_requests,
        bus,
        store,
        max_payload: state.nats.max_payload().saturating_sub(1024),
        previous: BTreeMap::new(),
    })
}

/// The key of the committed policy of `node`, which only the Hub reads.
fn head(node: &str) -> String {
    format!("state.{node}")
}

/// Removes what the bucket holds under the name `legacy` that the node `id` gave up.
///
/// # Errors
/// NATS did not do it, or the node's policy is not committed under its identity yet: its revisions go on from those under the
/// name.
pub(crate) async fn retire(state: &AppState, legacy: &str, id: NodeId) -> anyhow::Result<()> {
    use futures::TryStreamExt as _;

    let store = jetstream::new(state.nats.clone())
        .get_key_value(egress::bucket(&state.subject_prefix))
        .await;
    let store = match store {
        Ok(store) => store,
        // The publisher makes it before anybody gets a policy.
        Err(error) if missing(&error) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let former = store.get(head(legacy)).await?;
    if let Some(former) = former {
        let committed = store.get(head(&id.to_string())).await?;
        anyhow::ensure!(
            next_revision(committed.as_deref())? > next_revision(Some(&former))?,
            "the node's policy is not committed under its identity yet"
        );
    }
    let parts = format!("part.{legacy}.");
    let mut keys = store.keys().await?;
    let mut stale = vec![head(legacy), legacy.to_owned()];
    while let Some(key) = keys.try_next().await? {
        if key.starts_with(&parts) {
            stale.push(key);
        }
    }
    for key in stale {
        store.purge(key).await?;
    }
    Ok(())
}

fn missing(error: &jetstream::context::KeyValueError) -> bool {
    use jetstream::context::{GetStreamError, GetStreamErrorKind, KeyValueErrorKind};
    use std::error::Error as _;

    error.kind() == KeyValueErrorKind::GetBucket
        && error
            .source()
            .and_then(|source| source.downcast_ref::<GetStreamError>())
            .is_some_and(|source| {
                matches!(source.kind(), GetStreamErrorKind::JetStream(e)
                    if e.error_code() == jetstream::ErrorCode::STREAM_NOT_FOUND)
            })
}

fn next_revision(stored: Option<&[u8]>) -> anyhow::Result<u64> {
    let revision = match stored {
        None => 0,
        Some(head) => match Manifest::parse(head) {
            Some(manifest) => manifest.revision,
            None => Snapshot::decode(head)?.revision,
        },
    };
    revision
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("egress revision exhausted"))
}

impl Publisher {
    /// The way in for requests over the message bus.
    #[must_use]
    pub fn bus_requests(&self) -> BusRequests {
        self.bus.clone()
    }

    async fn publish(&mut self, state: &AppState) -> anyhow::Result<()> {
        let origin = state.node_http_address;
        let current = inventory()
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let mut wires = db::node_wire::all()
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        self.previous
            .retain(|id, _| wires.values().any(|wire| wire.id == *id));
        let mut failure = None;
        for (node, policy) in current {
            // A node that was recorded or removed since has a change of its own.
            let Some(wire) = wires.remove(&node) else {
                continue;
            };
            let told = (wire.token().unwrap_or_default(), policy);
            if self.previous.get(&wire.id) == Some(&told) {
                continue;
            }
            match self.write(&state.bus_link, &wire, &told.1, origin).await {
                Ok(()) => {
                    self.previous.insert(wire.id, told);
                }
                Err(error) => {
                    tracing::warn!(%node, %error, "publish egress policy");
                    self.previous.remove(&wire.id);
                    failure = Some(error);
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }

    /// Commits the node's `policy` under its identity, and announces it to whoever the node is on NATS now.
    async fn write(
        &self,
        bus: &Link,
        wire: &Wire,
        policy: &Policy,
        origin: Option<SocketAddr>,
    ) -> anyhow::Result<()> {
        let node = &wire.id.to_string();
        let key = head(node);
        let entry = self.store.entry(&key).await?;
        let expected = entry.as_ref().map_or(0, |entry| entry.revision);
        let mut next = next_revision(entry.as_ref().map(|entry| entry.value.as_ref()))?;
        if let Some(legacy) = &wire.legacy {
            // The agent keeps the newest revision it got, and takes no older one for a newer policy. A Hub from before
            // identities counted under the name.
            let former = self.store.get(head(legacy)).await?;
            next = next.max(next_revision(former.as_deref())?);
        }
        let (body, parts) = policy.snapshot(next, origin).encode(self.max_payload)?;
        if !parts.is_empty() {
            let manifest: Manifest = serde_json::from_slice(&body)?;
            for (index, part) in parts.into_iter().enumerate() {
                self.store.put(manifest.key(node, index), part).await?;
            }
        }
        // Core NATS delivers a CAS attempt before JetStream can reject it. Only
        // announce a snapshot on the node's key after its revision has committed.
        self.store.update(&key, body.clone(), expected).await?;
        // A node on the message bus asks for the committed head, whatever becomes of the announcement on NATS.
        bus.notify(wire.id, Notice::Egress);
        // Nobody listens while the node has no token. It asks for its policy when it comes back.
        let announced = match wire.token() {
            Some(token) => self.store.put(token, body).await.map(drop),
            None => Ok(()),
        };
        // A reader racing this replacement restarts its fetch from the committed head.
        if let Some(old) = entry.and_then(|entry| Manifest::parse(&entry.value)) {
            for index in 0..old.parts {
                if let Err(error) = self.store.purge(&old.key(node, index)).await {
                    tracing::warn!(%error, %node, "remove superseded egress part");
                }
            }
        }
        announced?;
        Ok(())
    }

    async fn answer(&mut self, state: &AppState, request: NodeRequest) -> anyhow::Result<()> {
        let reply = self.reply(state, &request.node, &request.payload).await?;
        request.reply.bytes(reply).await
    }

    async fn reply(
        &mut self,
        state: &AppState,
        node: &str,
        payload: &[u8],
    ) -> anyhow::Result<Bytes> {
        let action = if payload.is_empty() {
            None
        } else {
            Some(crate::asks::read::<Request>(payload)?)
        };
        // An import can beat the post-commit notification. Reconcile under the same
        // single writer before letting the destination start the guest.
        if matches!(action, Some(Request::Import)) {
            self.publish(state).await?;
        }
        let id = db::node_ids::require(node).await;
        let node = &id.map_err(|error| anyhow::anyhow!("{error}"))?.to_string();
        let head = self.store.get(head(node)).await?.unwrap_or_default();
        let reply = match action {
            Some(Request::Part { revision, index }) => match Manifest::parse(&head) {
                Some(m) if m.revision == revision && index < m.parts => self
                    .store
                    .get(m.key(node, index))
                    .await?
                    .unwrap_or_default(),
                _ => Default::default(),
            },
            _ => head,
        };
        Ok(reply)
    }

    /// Reconcile on startup, committed changes and broker reconnects. Retry only failed writes.
    pub async fn serve(mut self, state: AppState) {
        let mut connection = state.nats_connection.subscribe();
        loop {
            let failed = self
                .publish(&state)
                .await
                .inspect_err(|error| {
                    tracing::warn!(%error, "retrying egress reconciliation");
                })
                .is_err();
            let retry = tokio::time::sleep(Duration::from_secs(2));
            tokio::pin!(retry);
            loop {
                tokio::select! {
                    () = state.egress_changed.notified() => break,
                    () = &mut retry, if failed => break,
                    change = connection.changed() => {
                        if change.is_err() { return; }
                        if connection.borrow().1 {
                            self.previous.clear();
                            break;
                        }
                    }
                    request = self.requests.next() => {
                        let Some(request) = request else { return };
                        if let Err(error) = self.answer(&state, request).await {
                            tracing::warn!(%error, "answer egress snapshot request");
                        }
                    }
                    // It never ends: the publisher holds a way in itself.
                    Some(request) = self.bus_requests.recv() => {
                        let BusRequest { node, payload, reply } = request;
                        // A node that is gone meanwhile needs no answer.
                        let _ = reply.send(self.reply(&state, &node, &payload).await);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        db::egress::{Scope, replace},
        testing::instance,
    };
    use chrono::Utc;
    use futures::{FutureExt as _, StreamExt as _};
    use laravel::Application;

    #[laravel::test(app = crate::testing::testing)]
    async fn egress_snapshot_union_of_global_and_project() {
        let id = instance("shop").await;
        let other = instance("other").await;
        let project = db::instances::get(id).await.unwrap().unwrap().project_id;
        replace(Scope::Hub, &["global.org".into()]).await.unwrap();
        replace(
            Scope::Project(project),
            &["*.shop.org".into(), "global.org".into()],
        )
        .await
        .unwrap();
        let node = inventory().await.unwrap()["n1"].snapshot(1, None);
        assert_eq!(
            node.instances[&id.cast_unsigned()].allow,
            ["global.org", "*.shop.org"]
        );
        assert_eq!(node.instances[&other.cast_unsigned()].allow, ["global.org"]);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn egress_over_the_bus_waits_for_nobody_who_is_gone(app: Application) {
        let state = app.resolve::<AppState>().await;
        instance("shop").await;
        db::set_nats_key("n1", "key").await.unwrap();
        BusRequests::closed().answer_nodes(&state.asks);
        let refused = state.asks.test_ask(ask::EGRESS, "n1", "").await;
        assert_eq!(refused.unwrap_err().code, crate::asks::FAILED);
        let refused = state.asks.test_ask(ask::EGRESS, "stranger", "").await;
        assert_eq!(refused.unwrap_err().code, crate::asks::UNKNOWN_NODE);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn egress_snapshot_empty_union_allows_all() {
        let id = instance("shop").await;
        let node = inventory().await.unwrap()["n1"].snapshot(1, None);
        assert!(node.instances[&id.cast_unsigned()].allow.is_empty());
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn egress_snapshot_lifecycle_republishes(app: Application) {
        let state = app.resolve::<AppState>().await;
        let id = instance("shop").await;
        assert!(state.egress_changed.notified().now_or_never().is_some());
        db::insert_node("dest", "host", &[], Utc::now())
            .await
            .unwrap();
        let _ = state.egress_changed.notified().now_or_never();
        db::instances::move_to(id, "dest", "instance-1", "10.0.0.1", Utc::now())
            .await
            .unwrap();
        assert!(state.egress_changed.notified().now_or_never().is_some());
        let nodes = inventory().await.unwrap();
        assert!(nodes["n1"].members.is_empty());
        assert!(nodes["dest"].members.contains_key(&id.cast_unsigned()));
        let project = crate::testing::project("other").await;
        db::sql("UPDATE instances SET project_id = ?1 WHERE id = ?2")
            .unwrap()
            .bind(project)
            .bind(id)
            .update()
            .await
            .unwrap();
        crate::realtime::updated(crate::realtime::Record::Instance(id))
            .await
            .unwrap();
        assert!(state.egress_changed.notified().now_or_never().is_some());
        assert_ne!(nodes["dest"], inventory().await.unwrap()["dest"]);
        db::instances::delete(id).await.unwrap();
        assert!(state.egress_changed.notified().now_or_never().is_some());
        assert!(inventory().await.unwrap()["dest"].members.is_empty());
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn egress_snapshot_without_ai_router(app: Application) {
        let state = app.resolve::<AppState>().await;
        instance("shop").await;
        let _ = state.egress_changed.notified().now_or_never();
        replace(Scope::Hub, &["example.org".into()]).await.unwrap();
        assert!(state.egress_changed.notified().now_or_never().is_some());
        assert_eq!(inventory().await.unwrap()["n1"].global, ["example.org"]);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn egress_snapshot_transfer_covers_import_and_rollback(app: Application) {
        let state = app.resolve::<AppState>().await;
        let id = instance("shop").await;
        let now = Utc::now();
        db::insert_node("dest", "host", &[], now).await.unwrap();
        replace(Scope::Hub, &["example.org".into()]).await.unwrap();
        let mut op = db::Operation {
            id: uuid::Uuid::new_v4(),
            node: "n1".into(),
            kind: crate::operations::kinds::INSTANCE_TRANSFER.into(),
            input: serde_json::json!({"instance_id":id,"source":"n1","destination":"dest"}),
            status: db::Status::Running,
            result: None,
            error: None,
            error_code: None,
            created_at: now,
            finished_at: None,
        };
        db::insert_operation(&op).await.unwrap();
        let before = inventory().await.unwrap();
        for node in ["n1", "dest"] {
            assert_eq!(
                before[node].snapshot(1, None).instances[&id.cast_unsigned()].allow,
                ["example.org"]
            );
        }
        let _ = state.egress_changed.notified().now_or_never();
        op.status = db::Status::Failed;
        op.finished_at = Some(now);
        db::finish_operation(&op).await.unwrap();
        assert!(state.egress_changed.notified().now_or_never().is_some());
        let rollback = inventory().await.unwrap();
        assert_eq!(rollback["n1"], before["n1"]);
        assert!(rollback["dest"].members.is_empty());

        // Role relocation uses the same import order inside a parent Operation.
        op.id = uuid::Uuid::new_v4();
        op.node = "dest".into();
        op.kind = crate::operations::kinds::ROLE_RELOCATE.into();
        op.input =
            serde_json::json!({"role":"app-dev","from":"n1","to":"dest","instance_ids":[id]});
        op.status = db::Status::Running;
        op.finished_at = None;
        db::insert_operation(&op).await.unwrap();
        assert_eq!(inventory().await.unwrap()["dest"], before["dest"]);
    }

    #[test]
    fn egress_snapshot_revision_survives_restart() {
        let first = Policy::default().snapshot(next_revision(None).unwrap(), None);
        let stored = serde_json::to_vec(&first).unwrap();
        assert_eq!(next_revision(Some(&stored)).unwrap(), first.revision + 1);
        assert!(next_revision(Some(b"invalid")).is_err());
    }

    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_egress_snapshot_multipart_update_and_bootstrap() {
        let key = nkeys::KeyPair::new_user();
        let live = crate::nats_auth::tests::Live::start(&[("n1", &key)]).await;
        let app = crate::testing::testing();
        app.scope(async || {
            let mut state = (*app.resolve::<AppState>().await).clone();
            state.nats = live.hub.clone();
            state.subject_prefix = "alt".into();
            let id = instance("shop").await;
            db::node_wire::test_legacy("n1", None).await;
            let project_id = db::instances::get(id).await.unwrap().unwrap().project_id;
            for index in 1..32 {
                db::instances::insert(
                    &db::instances::NewInstance {
                        project_id,
                        node: "n1".into(),
                        worker_node: None,
                        name: format!("dev-{index}"),
                        branch: None,
                        root: None,
                        domain: None,
                        source_instance_id: None,
                        environment: Default::default(),
                    },
                    Utc::now(),
                )
                .await
                .unwrap();
            }
            let mut seed = 42_u64;
            let domains: Vec<String> = (0..256)
                .map(|_| {
                    (0..4)
                        .map(|_| {
                            (0..62)
                                .map(|_| {
                                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                                    char::from(b'a' + ((seed >> 32) % 26) as u8)
                                })
                                .collect::<String>()
                        })
                        .collect::<Vec<_>>()
                        .join(".")
                })
                .collect();
            let client = live.node("n1", &key).await;
            let mut updates = client
                .subscribe(egress::updates("alt", "n1"))
                .await
                .unwrap();
            client.flush().await.unwrap();
            let publisher = start(&state).await.unwrap();
            let check = async {
                let subject = egress::request("alt", "n1");
                let initial = updates.next().await.unwrap();
                assert_eq!(
                    Snapshot::decode(&initial.payload).unwrap().instances.len(),
                    32
                );
                replace(Scope::Hub, &domains).await.unwrap();
                let update = updates.next().await.unwrap().payload;
                let manifest = Manifest::parse(&update).unwrap();
                assert!(manifest.parts > 1);
                let full = egress::assemble(&client, &subject, update.clone())
                    .await
                    .unwrap();
                let snapshot = Snapshot::decode(&full).unwrap();
                assert_eq!(snapshot.instances.len(), 32);
                assert!(snapshot.instances.values().all(|i| i.allow == domains));
                let bootstrap = client
                    .request(subject.clone(), Default::default())
                    .await
                    .unwrap();
                assert_eq!(
                    egress::assemble(&client, &subject, bootstrap.payload)
                        .await
                        .unwrap(),
                    full
                );
                replace(Scope::Hub, &[]).await.unwrap();
                let cleared = updates.next().await.unwrap();
                assert!(Snapshot::decode(&cleared.payload).unwrap().revision > manifest.revision);
                assert!(egress::assemble(&client, &subject, update).await.is_err());
            };
            tokio::select! {
                () = publisher.serve(state.clone()) => panic!("publisher stopped"),
                result = tokio::time::timeout(Duration::from_secs(30), check) => result.unwrap(),
            }
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_egress_snapshot_revision_survives_restart() {
        let key = nkeys::KeyPair::new_user();
        let live = crate::nats_auth::tests::Live::start(&[("n1", &key)]).await;
        let app = crate::testing::testing();
        app.scope(async || {
            let mut state = (*app.resolve::<AppState>().await).clone();
            state.nats = live.hub.clone();
            state.subject_prefix = "alt".into();
            state.node_http_address = Some("10.0.0.1:8080".parse().unwrap());
            let id = instance("shop").await;
            db::node_wire::test_legacy("n1", None).await;
            let client = live.node("n1", &key).await;
            let mut updates = client
                .subscribe(egress::updates("alt", "n1"))
                .await
                .unwrap();
            client.flush().await.unwrap();
            let mut first = start(&state).await.unwrap();
            first.publish(&state).await.unwrap();
            drop(first);
            let publisher = start(&state).await.unwrap();
            db::set_nats_key("n1", "key").await.unwrap();
            publisher.bus_requests().answer_nodes(&state.asks);
            let check = async {
                let mut next = async || {
                    let msg = updates.next().await.unwrap();
                    serde_json::from_slice::<Snapshot>(&msg.payload).unwrap()
                };
                let before = next().await;
                let after = next().await;
                assert!(after.revision > before.revision);
                assert_eq!(after.origin, state.node_http_address);
                let reply = client
                    .request(egress::request("alt", "n1"), Default::default())
                    .await
                    .unwrap();
                assert_eq!(
                    serde_json::from_slice::<Snapshot>(&reply.payload).unwrap(),
                    after
                );
                // Over the message bus: the same revision from the same writer, also for the request before an import.
                let ask = async |payload: Vec<u8>| {
                    let answer = state.asks.test_ask(ask::EGRESS, "n1", payload).await;
                    answer.map_err(|refusal| refusal.code)
                };
                assert_eq!(ask(Vec::new()).await.unwrap(), reply.payload);
                let import = serde_json::to_vec(&Request::Import).unwrap();
                assert_eq!(ask(import).await.unwrap(), reply.payload);
                let part = Request::Part {
                    revision: after.revision,
                    index: 0,
                };
                let part = ask(serde_json::to_vec(&part).unwrap()).await.unwrap();
                assert!(part.is_empty(), "it is in one piece");
                let malformed = ask(b"synthetic-secret".to_vec()).await;
                assert_eq!(malformed, Err(crate::asks::INVALID.to_owned()));
                replace(Scope::Hub, &["example.org".into()]).await.unwrap();
                let changed = next().await;
                assert!(changed.revision > after.revision);
                assert_eq!(
                    changed.instances[&id.cast_unsigned()].allow,
                    ["example.org"]
                );
                db::instances::delete(id).await.unwrap();
                assert!(next().await.instances.is_empty());
            };
            tokio::select! {
                () = publisher.serve(state.clone()) => panic!("publisher stopped"),
                result = tokio::time::timeout(Duration::from_secs(10), check) => result.unwrap(),
            }
        })
        .await;
    }

    /// A node on the message bus hears that its policy changed, and gets the one that NATS announced.
    #[laravel::test(app = crate::testing::testing)]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_changed_policy_is_told_on_the_bus(app: laravel::Application) {
        use crate::live_bus::{LiveBus, identity};
        use orbit_bus_client::client::{Delivery, Event};

        let nats = crate::bus::test_nats::Nats::start().await;
        let mut state = (*app.resolve::<AppState>().await).clone();
        state.nats = nats.connect().await;
        let bus = LiveBus::serving(&state).await;
        let id = instance("shop").await;
        db::access::set_address("n1", Some("10.44.0.31"))
            .await
            .unwrap();
        let node = bus.join(&state, "n1").await;
        let publisher = start(&state).await.unwrap();
        publisher.bus_requests().answer_nodes(&state.asks);
        let own = identity("n1").await;
        let mut notices = node
            .subscribe(&format!("node.{own}.notice.egress"))
            .await
            .unwrap();
        let domains = ["example.com".to_owned()];
        let check = async {
            replace(Scope::Hub, &domains).await.unwrap();
            loop {
                let event = notices.next().await.unwrap();
                if !matches!(event, Event::Item(Delivery::Message { .. })) {
                    continue;
                }
                let subject = orbit_bus_proto::fleet::to_hub(ask::EGRESS, &own);
                let limit = Duration::from_secs(5);
                let head = node.call(&subject, Bytes::new(), limit).await.unwrap();
                // The first notice may be of the policy before.
                if Snapshot::decode(&head).unwrap().instances[&id.unsigned_abs()].allow == domains {
                    return;
                }
            }
        };
        tokio::select! {
            () = publisher.serve(state.clone()) => panic!("publisher stopped"),
            result = tokio::time::timeout(Duration::from_secs(20), check) => result.unwrap(),
        }
    }
}
