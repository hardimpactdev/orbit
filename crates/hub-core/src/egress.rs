//! Answers each node its internet policy, and tells the nodes when it changed.
use std::{collections::BTreeMap, time::Duration};

use axum::http::StatusCode;
use orbit_bus_proto::{MAX_PAYLOAD, fleet::Notice};
use orbit_proto::{ask, egress::Policy};

use crate::{
    AppState,
    api::{ApiError, ApiResult},
    asks::Failure,
    db,
};

async fn inventory() -> db::Result<BTreeMap<String, Policy>> {
    // One SQLite statement sees one committed version, including both ends of a move. One that waits for its turn counts too:
    // nothing looks at the size again once it runs.
    let rows = db::sql(
        "WITH placement(id, node) AS (
            SELECT id, node FROM instances
            UNION SELECT id, worker_node FROM instances WHERE worker_node IS NOT NULL
            UNION SELECT json_extract(params, '$.instance_id'), json_extract(params, '$.destination')
                FROM operations WHERE kind = 'instance.transfer' AND status IN ('queued', 'running')
            UNION SELECT member.value, o.node
                FROM operations o, json_each(o.params, '$.instance_ids') member
                WHERE o.kind = 'node.role_relocate' AND o.status IN ('queued', 'running')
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
            policy.instances.insert(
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
        let mut policies = inventory().await?;
        // A node the Hub no longer records may do nothing any more, and asks nothing any more either.
        let policy = policies
            .remove(&node)
            .ok_or_else(|| anyhow::anyhow!("no such node"))?;
        Ok::<_, Failure>(Policy { origin, ..policy })
    });
}

/// Refuses a change whose policy a node could not be given: it would go on with the one before. Call it in the change's own
/// transaction, once its lists or its placement are written.
///
/// # Errors
/// `422 egress.policy_too_large`.
pub async fn ensure_fits() -> ApiResult<()> {
    ensure_within(MAX_PAYLOAD).await
}

async fn ensure_within(limit: usize) -> ApiResult<()> {
    // The Hub's own address comes on top.
    const ORIGIN: usize = 64;
    for (node, policy) in inventory().await? {
        let size = serde_json::to_vec(&policy).map_or(usize::MAX, |bytes| bytes.len() + ORIGIN);
        if size > limit {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "egress.policy_too_large",
                format!(
                    "The internet policy of Node [{node}] would be too large to send. Shorten egress_allow_domains, or place fewer Projects there."
                ),
            ));
        }
    }
    Ok(())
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
    use orbit_proto::egress::Snapshot;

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
        let node = Snapshot::new(1, &inventory().await.unwrap()["n1"]);
        assert_eq!(
            node.instances[&id.cast_unsigned()].allow,
            ["global.org", "*.shop.org"]
        );
        assert_eq!(node.instances[&other.cast_unsigned()].allow, ["global.org"]);
    }

    /// 128 Instances with the longest lists come to 16 MB when each has its own copy. Each list goes over once, and what still
    /// would not fit is refused where it is written.
    #[laravel::test(app = crate::testing::testing)]
    async fn egress_policy_has_each_list_once_and_never_outgrows_a_message() {
        let id = instance("shop").await;
        let project = db::instances::get(id).await.unwrap().unwrap().project_id;
        for n in 0..127 {
            db::sql(
                "INSERT INTO instances (project_id, node, name, status, created_at, updated_at)
                 SELECT project_id, node, ?2, status, created_at, updated_at FROM instances WHERE id = ?1",
            )
            .unwrap()
            .bind(id)
            .bind(format!("copy-{n}"))
            .statement()
            .await
            .unwrap();
        }
        let list = |letter: &str| -> Vec<String> {
            (0..256)
                .map(|n| format!("{}{n:03}.example", letter.repeat(242)))
                .collect()
        };
        replace(Scope::Hub, &list("a")).await.unwrap();
        replace(Scope::Project(project), &list("b")).await.unwrap();
        let policy = &inventory().await.unwrap()["n1"];
        assert_eq!(policy.instances.len(), 128);
        let size = serde_json::to_vec(policy).unwrap().len();
        assert!(size < 200_000, "{size}");
        assert_eq!(
            Snapshot::new(1, policy).instances[&id.cast_unsigned()]
                .allow
                .len(),
            512
        );
        ensure_fits().await.unwrap();
        let error = ensure_within(size).await.unwrap_err();
        assert_eq!(error.code, "egress.policy_too_large");
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn egress_snapshot_empty_union_allows_all() {
        let id = instance("shop").await;
        let node = Snapshot::new(1, &inventory().await.unwrap()["n1"]);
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
        assert!(nodes["n1"].instances.is_empty());
        assert!(nodes["dest"].instances.contains_key(&id.cast_unsigned()));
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
        assert!(inventory().await.unwrap()["dest"].instances.is_empty());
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
                Snapshot::new(1, &before[node]).instances[&id.cast_unsigned()].allow,
                ["example.org"]
            );
        }
        // One that waits for its turn takes its room at once: the next request finds it taken.
        for status in ["queued", "running"] {
            db::sql("UPDATE operations SET status = ?2 WHERE id = ?1")
                .unwrap()
                .bind(op.id.to_string())
                .bind(status)
                .update()
                .await
                .unwrap();
            assert_eq!(inventory().await.unwrap(), before, "{status}");
        }
        let size = serde_json::to_vec(&before["dest"]).unwrap().len();
        let error = ensure_within(size).await.unwrap_err();
        assert_eq!(error.code, "egress.policy_too_large");
        let _ = state.egress_changed.notified().now_or_never();
        op.status = db::Status::Failed;
        op.finished_at = Some(now);
        db::finish_operation(&op).await.unwrap();
        assert!(state.egress_changed.notified().now_or_never().is_some());
        let rollback = inventory().await.unwrap();
        assert_eq!(rollback["n1"], before["n1"]);
        assert!(rollback["dest"].instances.is_empty());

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
        db::sql("UPDATE operations SET status = 'queued' WHERE id = ?1")
            .unwrap()
            .bind(op.id.to_string())
            .update()
            .await
            .unwrap();
        assert_eq!(inventory().await.unwrap()["dest"], before["dest"]);
    }
}
