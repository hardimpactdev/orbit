//! Answers each node its internet policy, and tells the nodes when it changed.
use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    time::Duration,
};

use orbit_bus_proto::fleet::Notice;
use orbit_proto::{ask, egress};

use crate::{AppState, asks::Failure, db};

/// Keep membership and source lists for change detection even when their union is unchanged.
#[derive(Default, Debug, PartialEq, Eq)]
struct Policy {
    global: Vec<String>,
    projects: BTreeMap<i64, Vec<String>>,
    members: BTreeMap<u64, i64>,
}

impl Policy {
    fn answer(&self, origin: Option<SocketAddr>) -> egress::Policy {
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
                (id, egress::Instance { allow })
            })
            .collect();
        egress::Policy { origin, instances }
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
        LEFT JOIN placement m ON m.node = n.name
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

/// Answers the nodes from now on. The answer is read when a node asks, so one that imports an Instance gets it with that
/// Instance in it, whether or not it heard of the change yet.
pub fn answer(state: &AppState) {
    let origin = state.node_http_address;
    state.asks.on(ask::EGRESS, move |node, _| async move {
        let policies = inventory().await?;
        // A node the Hub no longer records may do nothing any more, and asks nothing any more either.
        let policy = policies
            .get(&node)
            .ok_or_else(|| anyhow::anyhow!("no such node"))?;
        Ok::<_, Failure>(policy.answer(origin))
    });
}

/// Tells each node whose policy changed, after the change was committed.
pub async fn announce(state: AppState) {
    // Nobody was told anything yet: every node asks when it connects.
    let mut told = None;
    loop {
        match inventory().await {
            Ok(current) => {
                if let Some(told) = &told {
                    for node in changed(told, &current) {
                        state.bus.notify(node, Notice::Egress).await;
                    }
                }
                told = Some(current);
                state.egress_changed.notified().await;
            }
            Err(error) => {
                tracing::warn!(%error, "read the internet policies; trying again");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

/// The nodes whose policy is another one now.
fn changed<'a>(
    before: &'a BTreeMap<String, Policy>,
    now: &'a BTreeMap<String, Policy>,
) -> impl Iterator<Item = &'a String> {
    now.iter()
        .filter(|(node, policy)| before.get(*node) != Some(*policy))
        .map(|(node, _)| node)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        db::egress::{Scope, replace},
        testing::instance,
    };
    use chrono::Utc;
    use futures::FutureExt as _;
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
        let node = inventory().await.unwrap()["n1"].answer(None);
        assert_eq!(
            node.instances[&id.cast_unsigned()].allow,
            ["global.org", "*.shop.org"]
        );
        assert_eq!(node.instances[&other.cast_unsigned()].allow, ["global.org"]);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn egress_snapshot_empty_union_allows_all() {
        let id = instance("shop").await;
        let node = inventory().await.unwrap()["n1"].answer(None);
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
        let emptied = inventory().await.unwrap();
        assert!(changed(&nodes, &emptied).eq(["dest"]));
        assert_eq!(changed(&emptied, &emptied).count(), 0);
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
                before[node].answer(None).instances[&id.cast_unsigned()].allow,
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
}
