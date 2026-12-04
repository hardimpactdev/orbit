//! Resolve the serving Nodes of an existing public Route mutation.

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};

use crate::activity_http::{Answer, NodeRow, allows_serving, error, gateway_nodes_access};

#[derive(laravel::db::FromRow)]
struct StoredRoute {
    kind: String,
    node_id: Option<i64>,
    cluster_id: Option<i64>,
    proxy_node: Option<i64>,
}

#[derive(laravel::db::FromRow)]
struct RemovedRoute {
    input: String,
    node_id: Option<i64>,
}

#[derive(laravel::db::FromRow)]
struct NodeId {
    id: i64,
}

pub struct Replay<'a> {
    pub kind: &'a str,
    pub key: &'a str,
}

/// Resolve the Node access set and verify it before checking replay or the
/// request body. The caller still validates the keyed fingerprint.
pub async fn check(
    tx: &mut AnyTransaction<'_>,
    caller: &NodeRow,
    route_id: i64,
    replay: Option<Replay<'_>>,
) -> laravel::Result<Result<(), Answer>> {
    let route = tx
        .query(
            "select r.kind, r.node_id, r.cluster_id, p.node_id as proxy_node
         from routes r left join route_custom_proxies p on p.route_id=r.id where r.id=?",
        )
        .bind(route_id)
        .select_one_as::<StoredRoute>()
        .await?;
    let removed = route.is_none();
    let (ids, require_all) = if let Some(route) = route {
        let require_all = route.kind == "custom_proxy" && route.cluster_id.is_some();
        let ids = match (route.kind.as_str(), route.cluster_id, route.node_id) {
            ("custom_proxy", Some(cluster), _) => {
                let Some(proxy) = route.proxy_node else {
                    return Ok(Err(not_found()));
                };
                let ingress = tx.query(
                    "select node_id from node_roles where role='ingress' and cluster_id=?
                     and (status in ('active','provisioning') or (status='failed' and substr(failed_step,1,9)='converge:'))
                     order by id limit 1",
                ).bind(cluster).scalar::<i64>().await?;
                ingress.into_iter().chain([proxy]).collect()
            }
            (_, _, Some(node)) => vec![node],
            (_, Some(cluster), None) => {
                if tx
                    .query("select id from clusters where id=?")
                    .bind(cluster)
                    .scalar::<i64>()
                    .await?
                    .is_none()
                {
                    return Ok(Err(not_found()));
                }
                tx.query("select id from nodes where cluster_id=? order by id")
                    .bind(cluster)
                    .select_as::<NodeId>()
                    .await?
                    .into_iter()
                    .map(|row| row.id)
                    .collect()
            }
            _ => return Ok(Err(not_found())),
        };
        (ids, require_all)
    } else {
        let Some(replay) = replay else {
            return Ok(Err(not_found()));
        };
        let row = tx.query(
            "select input,node_id from operations where kind=? and target_type='route' and target_id=? and idempotency_key=?",
        ).bind(replay.kind).bind(route_id).bind(replay.key).select_one_as::<RemovedRoute>().await?;
        let Some(row) = row else {
            return Ok(Err(not_found()));
        };
        let input: Value = serde_json::from_str(&row.input)
            .map_err(|_| laravel::abort_with(500, "route.replay_invalid"))?;
        let ids = match input.get("access_node_ids").and_then(Value::as_array) {
            Some(nodes) => nodes
                .iter()
                .map(Value::as_i64)
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| laravel::abort_with(500, "route.replay_invalid"))?,
            None => row.node_id.into_iter().collect(),
        };
        (ids, input["public_process"] == true)
    };

    let mut serving = Vec::with_capacity(ids.len());
    for id in ids {
        let node = tx
            .query("select id,name from nodes where id=?")
            .bind(id)
            .select_one_as::<NodeRow>()
            .await?;
        match node {
            Some(node) => serving.push(node),
            None if removed => {
                return Ok(gateway_nodes_access(caller).await?.map_or(Ok(()), Err));
            }
            None => return Ok(Err(not_found())),
        }
    }
    let Some(first) = serving.first() else {
        return Ok(gateway_nodes_access(caller).await?.map_or(Ok(()), Err));
    };
    for node in &serving {
        let allows = allows_serving(caller.id, node.id).await?;
        if require_all && !allows {
            return Ok(Err(denial(caller, node)));
        }
        if !require_all && allows {
            return Ok(Ok(()));
        }
    }
    Ok(if require_all {
        Ok(())
    } else {
        Err(denial(caller, first))
    })
}

fn denial(caller: &NodeRow, serving: &NodeRow) -> Answer {
    error(
        StatusCode::FORBIDDEN,
        "node_access.required",
        "Node access is required.",
        json!({
            "consumer_node": {"id": caller.id, "name": caller.name},
            "serving_node": {"id": serving.id, "name": serving.name},
        }),
    )
}

fn not_found() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!({}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_public_process_routes_and_their_receipts_require_each_serving_node()
    -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let path = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(path),
                );
            })
            .create();
        app.scope(async || {
            let db = crate::activity_http::gateway_db()?;
            for sql in [
                "create table nodes (id integer primary key,name text,cluster_id integer,status text)",
                "create table node_roles (id integer primary key,node_id integer,role text,status text,cluster_id integer,failed_step text)",
                "create table node_access (consumer_node_id integer,serving_node_id integer)",
                "create table settings (scope_type text,scope_id integer,key text,value text,is_secret integer)",
                "create table clusters (id integer primary key)",
                "create table routes (id integer primary key,kind text,cluster_id integer,node_id integer)",
                "create table route_custom_proxies (route_id integer,node_id integer)",
                "create table operations (kind text,target_type text,target_id integer,idempotency_key text,input text,node_id integer)",
                "insert into nodes values (1,'gateway',null,'active'), (2,'east',5,'active'), (3,'west',5,'active'), (7,'caller',null,'active')",
                "insert into node_roles (node_id,role,status) values (1,'gateway','active')",
                "insert into clusters values (5)",
                "insert into routes values (11,'app',5,null), (13,'custom_proxy',5,null)",
                "insert into node_roles (node_id,role,status,cluster_id) values (2,'ingress','active',5)",
                "insert into route_custom_proxies values (13,3)",
                "insert into node_access values (7,2)",
                r#"insert into operations values ('route.destroy','route',12,'key','{"access_node_ids":[2,3],"public_process":true}',2)"#,
            ] {
                db.query(sql).statement().await?;
            }
            let caller = NodeRow { id: 7, name: "caller".into() };
            let mut tx = db.begin().await?;
            assert!(check(&mut tx, &caller, 11, None).await?.is_ok());
            let denied = check(&mut tx, &caller, 13, None).await?.unwrap_err();
            assert_eq!(denied.0, StatusCode::FORBIDDEN);
            assert_eq!(denied.1["error"]["details"]["serving_node"]["id"], 3);
            let replay = Replay { kind: "route.destroy", key: "key" };
            let denied = check(&mut tx, &caller, 12, Some(replay)).await?.unwrap_err();
            assert_eq!(denied.0, StatusCode::FORBIDDEN);
            assert_eq!(denied.1["error"]["details"]["serving_node"]["id"], 3);
            assert_eq!(check(&mut tx, &caller, 12, None).await?.unwrap_err().0, StatusCode::NOT_FOUND);
            Ok(())
        })
        .await
    }
}
