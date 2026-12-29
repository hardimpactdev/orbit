use chrono::Utc;
use serde_json::json;

use super::*;
use crate::db::{self, node_removal, node_settings};
use crate::operations::{self, kind};
use crate::testing::node_lock;

async fn node(name: &str) -> NodeId {
    assert!(db::insert_node(name, "h", &[], Utc::now()).await.unwrap());
    require(name).await.unwrap()
}

async fn refused(statement: &'static str) -> String {
    sql(statement)
        .unwrap()
        .statement()
        .await
        .unwrap_err()
        .to_string()
}

#[laravel::test(app = crate::testing::testing)]
async fn a_node_keeps_the_random_identity_it_was_recorded_with() {
    let first = node("Beast").await;
    assert!(
        db::access::insert_operator_node("phone", "10.44.0.30", "ios", Utc::now())
            .await
            .unwrap()
    );
    let phone = require("phone").await.unwrap();
    assert_ne!(first, phone);

    let no_id =
        refused("INSERT INTO nodes (id, name, host, created_at) VALUES (NULL, 'x', 'h', 't')");
    assert!(no_id.await.contains("NOT NULL constraint failed: nodes.id"));
    let without = refused("INSERT INTO nodes (name, host, created_at) VALUES ('x', 'h', 't')");
    assert!(
        without
            .await
            .contains("NOT NULL constraint failed: nodes.id")
    );
    let moved = refused("UPDATE nodes SET id = '00000000-0000-4000-8000-000000000001'");
    assert!(moved.await.contains("node.id_immutable"));

    // One name in two spellings would be one selector for two nodes.
    assert!(
        !db::insert_node("beast", "h", &[], Utc::now())
            .await
            .unwrap()
    );
    assert!(
        !db::access::insert_operator_node("PHONE", "10.44.0.31", "ios", Utc::now())
            .await
            .unwrap()
    );
    let spelled = refused("UPDATE nodes SET name = 'PHONE' WHERE name = 'Beast'").await;
    assert!(spelled.contains("UNIQUE constraint failed"), "{spelled}");

    // The same name and address later are another node.
    assert!(node_removal::delete("phone", false).await.unwrap());
    db::access::insert_operator_node("phone", "10.44.0.30", "ios", Utc::now())
        .await
        .unwrap();
    assert_ne!(require("phone").await.unwrap(), phone);
}

/// A rename writes `nodes.name` and nothing that refers to the node.
#[laravel::test(app = crate::testing::testing)]
async fn a_rename_changes_only_the_name() {
    let id = node("laptop").await;
    node("serving").await;
    db::access::add_grant("laptop", "serving", Utc::now())
        .await
        .unwrap();
    db::set_role("laptop", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    let op = operations::record("laptop", kind::ACTION, json!({"node": "laptop"}))
        .await
        .unwrap();
    let references = async || {
        let row = sql(
            "SELECT (SELECT group_concat(consumer || serving) FROM node_access),
                    (SELECT group_concat(node || role) FROM node_roles),
                    (SELECT group_concat(node || params) FROM operations)",
        )
        .unwrap()
        .select_one()
        .await
        .unwrap()
        .unwrap();
        [0, 1, 2].map(|column| row.try_get::<String>(column).unwrap())
    };
    let before = references().await;
    assert!(
        before.iter().all(|text| text.contains(&id.to_string())),
        "{before:?}"
    );
    assert!(
        before.iter().all(|text| !text.contains("laptop")),
        "{before:?}"
    );

    db::transaction(async |_| node_settings::rename(id, "studio").await)
        .await
        .unwrap();

    assert_eq!(references().await, before);
    assert_eq!(find("laptop").await.unwrap(), None);
    assert_eq!(require("studio").await.unwrap(), id);
    assert!(db::access::has_grant("studio", "serving").await.unwrap());
    let shown = db::get_operation(op.id).await.unwrap().unwrap();
    assert_eq!(shown.node, "studio");
    assert_eq!(shown.input, json!({"node": "studio"}));

    // Another node that takes the old name gets nothing of it.
    node("laptop").await;
    assert!(!db::access::has_grant("laptop", "serving").await.unwrap());
    assert_eq!(
        db::get_operation(op.id).await.unwrap().unwrap().node,
        "studio"
    );
}

/// Each member of an input that names a node is stored as its identity, and only those.
#[laravel::test(app = crate::testing::testing)]
async fn an_operation_holds_the_identities_of_its_nodes() {
    let (a, b) = (node("a").await, node("b").await);
    for (node, kind, input, stored) in [
        (
            kinds::CONVERGE_MANY,
            kind::NODE_CONVERGE,
            json!({"nodes": ["a", "b"], "full": true}),
            json!({"nodes": [a.to_string(), b.to_string()], "full": true}),
        ),
        (
            "a",
            kinds::ROLE_RELOCATE,
            json!({"role": "bus", "from": "b"}),
            json!({"role": "bus", "from": b.to_string()}),
        ),
        (
            "a",
            kinds::INSTANCE_TRANSFER,
            json!({"source": "a", "destination": "b", "worker_node": null}),
            json!({"source": a.to_string(), "destination": b.to_string(), "worker_node": null}),
        ),
        // A firewall rule's source is an address, here one spelled like a node.
        (
            "a",
            kinds::firewall::ALLOW,
            json!({"source": "b"}),
            json!({"source": "b"}),
        ),
        (
            "a",
            kinds::MACOS_IOS_DELIVERY,
            json!({"device_node": "b", "device_alias": "b"}),
            json!({"device_node": b.to_string(), "device_alias": "b"}),
        ),
    ] {
        let op = operations::record(node, kind, input.clone()).await.unwrap();
        let row = sql("SELECT node, params FROM operations WHERE id = ?1")
            .unwrap()
            .bind(op.id.to_string())
            .select_one()
            .await
            .unwrap()
            .unwrap();
        let expected = if node == "a" {
            a.to_string()
        } else {
            node.to_owned()
        };
        assert_eq!(row.try_get::<String>(0).unwrap(), expected, "{kind}");
        assert_eq!(db::json::<Value>(&row, 1).unwrap(), stored, "{kind}");
        let read = db::get_operation(op.id).await.unwrap().unwrap();
        assert_eq!((read.node.as_str(), &read.input), (node, &input), "{kind}");
    }
    // A name nobody has could be another node's by the time the Operation runs.
    for (node, input) in [("ghost", json!({})), ("a", json!({"worker_node": "ghost"}))] {
        let refused = operations::record(node, kind::ACTION, input)
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("node ghost not found"),
            "{refused}"
        );
    }
}

/// A restart finds the node an open Operation was for: under its new name, and never another node under the old one.
#[laravel::test(app = crate::testing::testing)]
async fn an_open_operation_stays_with_its_node_across_a_restart(app: laravel::Application) {
    let state = crate::testing::state(&app).await;
    let (moved, gone) = (node("moved").await, node("gone").await);
    let [renamed, orphan] = [("moved", "gone"), ("gone", "moved")].map(|(node, worker)| {
        operations::record(
            node,
            kinds::instances::DEPLOY,
            json!({"instance_id": 1, "worker_node": worker}),
        )
    });
    let (renamed, orphan) = (renamed.await.unwrap(), orphan.await.unwrap());
    db::transaction(async |_| node_settings::rename(moved, "new").await)
        .await
        .unwrap();
    assert!(node_removal::delete("gone", false).await.unwrap());
    // Two other nodes take both names.
    let (other, another) = (node("moved").await, node("gone").await);

    let open = db::running_operations().await.unwrap();
    assert_eq!(open.len(), 2);
    assert_eq!(open[0].node, "new");
    assert_eq!(open[0].input["worker_node"], json!(gone.to_string()));
    assert_eq!(open[1].node, gone.to_string());
    assert_eq!(open[1].input["worker_node"], "new");
    // People still read what the node was called.
    let shown = db::get_operation(orphan.id).await.unwrap().unwrap();
    assert_eq!(
        (shown.node.as_str(), &shown.input["worker_node"]),
        ("gone", &json!("new"))
    );

    for id in [renamed.id, orphan.id] {
        state.locks.release(id);
    }
    operations::resume(&state, |state, op| {
        assert!(state.locks.has_queued_operation(op.id));
        assert!(op.node == "new" || op.node.parse::<NodeId>().is_ok());
        Some(operations::Resumed::from(
            Box::pin(std::future::pending()) as operations::Job
        ))
    })
    .await
    .unwrap();
    for id in [moved, gone] {
        assert!(state.locks.held(&crate::locks::Key::node(id)));
    }
    for id in [other, another] {
        assert!(!state.locks.held(&crate::locks::Key::node(id)));
    }
    assert_eq!(node_lock("new").await, crate::locks::Key::node(moved));
}
