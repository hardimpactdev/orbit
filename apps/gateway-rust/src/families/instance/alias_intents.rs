//! Shared intent capture for public Instance aliases.

use std::collections::BTreeSet;
mod attachments;
pub(crate) mod branch;
pub(crate) mod clone_environment;
pub(crate) mod create_request;
pub(crate) mod destruction;
pub(crate) mod placement;
pub(crate) mod route;

use laravel::db::AnyTransaction;
use serde_json::{Map, Value, json};

use super::completion::CompleteSource;
use crate::{engine, route_publication};

/// Assemble the completion from its admitted create lineage and the current
/// rendered Process units. Database intent remains pinned to the create.
#[allow(
    dead_code,
    reason = "The Conn public aliases will call this during admission"
)]
pub(crate) fn completion(
    instance: i64,
    source: &CompleteSource,
    processes: Vec<Value>,
    publication: Option<Map<String, Value>>,
) -> laravel::Result<Value> {
    let invalid = || engine::fail("engine.instance_plan_mismatch");
    let original = &source.create_input["direct_provisioning"];
    let mut container = original["container"].clone();
    if !container.is_object()
        || !source.create_input["ssh_execution"].is_object()
        || processes.iter().any(|unit| !unit.is_object())
    {
        return Err(invalid());
    }
    container["processes"] = json!(processes);
    let route = &source.create_input["route_id"];
    let mut intent = json!({
        "instance_id": instance,
        "project_id": source.project_id,
        "node_id": source.node_id,
        "name": source.name,
        "create_operation_id": source.create_operation_id,
        "route_id": route,
        "ssh_execution": source.create_input["ssh_execution"],
        "direct_provisioning": {
            "instance_id": instance,
            "database": original["database"],
            "server_database": original["server_database"],
            "server_valkey": original["server_valkey"],
            "container": container,
        },
    });
    if let Some(publication) = publication {
        if !route.as_i64().is_some_and(|id| id > 0)
            || publication
                .get("route_create")
                .is_none_or(|create| create["route_id"] != *route)
        {
            return Err(invalid());
        }
        let fields = intent.as_object_mut().ok_or_else(invalid)?;
        if publication.keys().any(|name| fields.contains_key(name)) {
            return Err(invalid());
        }
        fields.extend(publication);
    }
    Ok(intent)
}

/// Acquire all publishing Nodes for an unpublished Route under the caller's
/// writer reservation, before the completion binder checks the holds.
#[allow(
    dead_code,
    reason = "The Conn public aliases will call this during admission"
)]
pub(crate) async fn hold_publication(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    intent: &Value,
) -> laravel::Result<()> {
    let route = &intent["route_create"];
    if route.is_null() {
        return Ok(());
    }
    let mut nodes = BTreeSet::new();
    publishing_nodes(route, &mut nodes)?;
    for &node in &nodes {
        if route_publication::held(tx, node).await? {
            return Err(laravel::abort_with(409, "route.publication_held"));
        }
    }
    let now = engine::now();
    for node in nodes {
        route_publication::acquire(tx, operation, node, &now).await?;
    }
    Ok(())
}

/// Bind an already recorded completion. Return a start notification only for
/// the signed plan; the native workflow has its own durable start record.
#[allow(
    dead_code,
    reason = "The Conn public aliases will call this during admission"
)]
pub(crate) async fn bind_completion(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    intent: &Value,
    budget_seconds: i64,
    signed_executor_qualified: bool,
) -> laravel::Result<Option<i64>> {
    hold_publication(tx, operation, intent).await?;
    super::admission::bind_prepared(
        tx,
        operation,
        super::admission::PreparedPlan::Complete {
            signed_executor_qualified,
        },
        budget_seconds,
    )
    .await?;
    tx.query("select id from operations where id=? and json_extract(state,'$.engine.owner')='rust'")
        .bind(operation)
        .scalar()
        .await
}

pub(super) fn publishing_nodes(value: &Value, nodes: &mut BTreeSet<i64>) -> laravel::Result<()> {
    match value {
        Value::Object(fields) => {
            if let Some(publications) = fields.get("publications").and_then(Value::as_array) {
                for publication in publications
                    .iter()
                    .filter(|publication| publication["serves_routes"] == true)
                {
                    let node = publication["node_id"]
                        .as_i64()
                        .filter(|id| *id > 0)
                        .ok_or_else(|| engine::fail("engine.instance_plan_mismatch"))?;
                    nodes.insert(node);
                }
            }
            for child in fields.values() {
                publishing_nodes(child, nodes)?;
            }
        }
        Value::Array(children) => {
            for child in children {
                publishing_nodes(child, nodes)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_pins_database_lineage_and_takes_current_units() -> laravel::Result<()> {
        let source = CompleteSource {
            create_operation_id: 23,
            project_id: 11,
            node_id: 2,
            name: "work".into(),
            create_input: json!({
                "ssh_execution": {"control_node_id": 1},
                "route_id": 5,
                "direct_provisioning": {
                    "database": {"name": "pinned"},
                    "server_database": {"server_id": 4},
                    "container": {"name": "instance-17", "processes": [{"id": 8}]},
                },
            }),
        };
        let route = json!({"route_id": 5, "publications": [
            {"node_id": 2, "serves_routes": true},
            {"node_id": 3, "serves_routes": false},
            {"node_id": 2, "serves_routes": true},
        ]});
        let publication = Map::from_iter([("route_create".into(), route)]);
        let intent = completion(17, &source, vec![json!({"id": 9})], Some(publication))?;
        assert_eq!(intent["create_operation_id"], 23);
        assert_eq!(
            intent["direct_provisioning"]["server_database"]["server_id"],
            4
        );
        assert_eq!(
            intent["direct_provisioning"]["container"]["processes"],
            json!([{"id": 9}])
        );
        let mut nodes = BTreeSet::new();
        publishing_nodes(&intent["route_create"], &mut nodes)?;
        assert_eq!(nodes, BTreeSet::from([2]));
        let invalid = Map::from_iter([("route_create".into(), json!({"route_id": 6}))]);
        assert!(completion(17, &source, vec![], Some(invalid)).is_err());
        Ok(())
    }
    #[tokio::test]
    async fn publication_conflict_creates_no_partial_holds() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        app.scope(async || {
            let db = crate::activity_http::gateway_db()?;
            for sql in [
                "create table route_publication_holds (node_id integer primary key, operation_id integer, created_at text)",
                "create table route_withdrawal_holds (node_id integer primary key, operation_id integer)",
                "insert into route_withdrawal_holds values (4, 10)",
            ] {
                db.query(sql).statement().await?;
            }
            let mut tx = db.begin().await?;
            let intent = json!({"route_create": {"publications": [
                {"node_id": 2, "serves_routes": true},
                {"node_id": 4, "serves_routes": true},
            ]}});
            assert!(hold_publication(&mut tx, 20, &intent).await.is_err());
            assert_eq!(
                tx.query("select count(*) from route_publication_holds").scalar::<i64>().await?,
                Some(0)
            );
            tx.query("delete from route_withdrawal_holds").statement().await?;
            hold_publication(&mut tx, 20, &intent).await?;
            assert_eq!(
                tx.query("select count(*) from route_publication_holds where operation_id=20")
                    .scalar::<i64>().await?,
                Some(2)
            );
            tx.rollback().await?;
            assert_eq!(
                db.query("select count(*) from route_publication_holds").scalar::<i64>().await?,
                Some(0)
            );
            Ok(())
        })
        .await
    }
}
