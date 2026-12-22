//! A single writer publishes committed policy and placement changes, including empty nodes.
use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    time::Duration,
};

use async_nats::jetstream::{self, kv};
use orbit_proto::egress::{self, Instance, Snapshot};

use crate::{AppState, db, node_requests::NodeRequests};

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
        "SELECT n.name, h.egress_allow_domains, i.id, i.project_id, p.egress_allow_domains
        FROM nodes n CROSS JOIN hub_egress h
        LEFT JOIN instances i ON i.node = n.name OR i.worker_node = n.name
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

/// Node-scoped bootstrap requests and the durable last revision for each node.
pub struct Publisher {
    requests: NodeRequests,
    store: kv::Store,
    max_payload: usize,
    previous: BTreeMap<String, Policy>,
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
    Ok(Publisher {
        requests,
        store,
        max_payload: state.nats.max_payload().saturating_sub(1024),
        previous: BTreeMap::new(),
    })
}

fn next_revision(stored: Option<&[u8]>) -> anyhow::Result<u64> {
    let revision = stored
        .map(Snapshot::decode)
        .transpose()?
        .map_or(0, |snapshot| snapshot.revision);
    revision
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("egress revision exhausted"))
}

impl Publisher {
    async fn publish(&mut self, origin: Option<SocketAddr>) -> anyhow::Result<()> {
        let current = inventory()
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        self.previous.retain(|node, _| current.contains_key(node));
        let mut failure = None;
        for (node, policy) in current {
            if self.previous.get(&node) == Some(&policy) {
                continue;
            }
            match self.write(&node, &policy, origin).await {
                Ok(()) => {
                    self.previous.insert(node, policy);
                }
                Err(error) => {
                    tracing::warn!(%node, %error, "publish egress policy");
                    self.previous.remove(&node);
                    failure = Some(error);
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }

    async fn write(
        &self,
        node: &str,
        policy: &Policy,
        origin: Option<SocketAddr>,
    ) -> anyhow::Result<()> {
        let key = format!("state.{node}");
        let entry = self.store.entry(&key).await?;
        let expected = entry.as_ref().map_or(0, |entry| entry.revision);
        let next = next_revision(entry.as_ref().map(|entry| entry.value.as_ref()))?;
        let body = axum::body::Bytes::from(policy.snapshot(next, origin).encode(self.max_payload)?);
        // Core NATS delivers a CAS attempt before JetStream can reject it. Only
        // announce a snapshot on the node's key after its revision has committed.
        self.store.update(&key, body.clone(), expected).await?;
        self.store.put(node, body).await?;
        Ok(())
    }

    /// Reconcile on startup, committed changes and broker reconnects. Retry only failed writes.
    pub async fn serve(mut self, state: AppState) {
        let mut connection = state.nats_connection.subscribe();
        loop {
            let failed = self
                .publish(state.node_http_address)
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
                        let result: anyhow::Result<()> = async {
                            if let Some(value) = self.store.get(format!("state.{}", request.node)).await? {
                                request.reply.bytes(value).await?;
                            }
                            Ok(())
                        }.await;
                        if let Err(error) = result {
                            tracing::warn!(%error, "answer egress snapshot request");
                        }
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

    #[test]
    fn egress_snapshot_revision_survives_restart() {
        let first = Policy::default().snapshot(next_revision(None).unwrap(), None);
        let stored = serde_json::to_vec(&first).unwrap();
        assert_eq!(next_revision(Some(&stored)).unwrap(), first.revision + 1);
        assert!(next_revision(Some(b"invalid")).is_err());
    }

    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_egress_snapshot_revision_survives_restart() {
        let key = nkeys::KeyPair::new_user();
        let live = crate::nats_auth::tests::Live::start(&[("n1", &key)]).await;
        let app = crate::testing::testing();
        app.scope(async || {
            let mut state = (*app.resolve::<AppState>().await).clone();
            state.nats = live.gateway.clone();
            state.subject_prefix = "alt".into();
            state.node_http_address = Some("10.0.0.1:8080".parse().unwrap());
            let id = instance("shop").await;
            let client = live.node("n1", &key).await;
            let mut updates = client
                .subscribe(egress::updates("alt", "n1"))
                .await
                .unwrap();
            client.flush().await.unwrap();
            let mut first = start(&state).await.unwrap();
            first.publish(state.node_http_address).await.unwrap();
            drop(first);
            let publisher = start(&state).await.unwrap();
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
}
