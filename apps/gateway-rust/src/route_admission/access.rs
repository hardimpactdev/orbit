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
    let ids = if let Some(route) = route {
        match (route.kind.as_str(), route.cluster_id, route.node_id) {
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
        }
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
        match input.get("access_node_ids").and_then(Value::as_array) {
            Some(nodes) => nodes
                .iter()
                .map(Value::as_i64)
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| laravel::abort_with(500, "route.replay_invalid"))?,
            None => row.node_id.into_iter().collect(),
        }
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
    if serving.is_empty() {
        return Ok(gateway_nodes_access(caller).await?.map_or(Ok(()), Err));
    }
    for node in serving {
        if !allows_serving(caller.id, node.id).await? {
            return Ok(Err(error(
                StatusCode::FORBIDDEN,
                "node_access.required",
                "Node access is required.",
                json!({"consumer_node":{"id":caller.id,"name":caller.name},
                    "serving_node":{"id":node.id,"name":node.name}}),
            )));
        }
    }
    Ok(Ok(()))
}

fn not_found() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!({}),
    )
}
