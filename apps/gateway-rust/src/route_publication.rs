//! Shared Route publication checks for Gateway admissions.
use laravel::db::AnyTransaction;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::route_engine::{invalid, text};

/// Check both kinds of publication hold in the caller's admission transaction.
pub(crate) async fn held(tx: &mut AnyTransaction<'_>, node: i64) -> laravel::Result<bool> {
    Ok(tx
        .query(
            "select operation_id from route_publication_holds where node_id = ? union all
             select operation_id from route_withdrawal_holds where node_id = ? limit 1",
        )
        .bind(node)
        .bind(node)
        .scalar::<i64>()
        .await?
        .is_some())
}

/// Reserve the Node for the admitted Operation in the same writer transaction.
pub(crate) async fn acquire(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    node: i64,
    at: &str,
) -> laravel::Result<()> {
    tx.query(
        "insert into route_publication_holds (node_id,operation_id,created_at) values (?, ?, ?)",
    )
    .bind(node)
    .bind(operation)
    .bind(at)
    .statement()
    .await?;
    Ok(())
}

/// Verify the rendered configuration against its version and listener metadata.
pub(crate) fn validate_caddy_snapshot(caddy: &Value) -> laravel::Result<(&str, String)> {
    let content = text(caddy, "content")?;
    let hash = hex::encode(Sha256::digest(content.as_bytes()));
    let addresses = caddy["listen_addresses"].as_array();
    if !content.starts_with("# Managed by Orbit: Node Caddy build\n")
        || caddy["version"] != hash[..32]
        || caddy["unserved"].as_bool().is_none()
        || addresses.is_none_or(|rows| {
            rows.iter().any(|row| {
                row.as_str()
                    .is_none_or(|ip| ip.parse::<std::net::Ipv4Addr>().is_err())
            })
        })
    {
        return Err(invalid("caddy.input_invalid"));
    }
    Ok((content, hash))
}

/// Snapshot the public Route DTO under the writer transaction. The broadcaster
/// reads the outbox only after this transaction commits.
pub(crate) async fn stage_record(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    created: bool,
) -> laravel::Result<()> {
    if crate::broadcast_stage::enabled() {
        stage_snapshot(tx, route, created).await?;
    }
    Ok(())
}

async fn stage_snapshot(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    created: bool,
) -> laravel::Result<()> {
    tx.query(
        "insert into rust_broadcast_outbox(event, channel, snapshot)
         select ?, 'orbit', json_object(
            'id', r.id, 'kind', r.kind, 'project_id', r.project_id, 'node_id', r.node_id,
            'cluster_id', r.cluster_id, 'generation_basis_node_id', r.generation_basis_node_id,
            'domain', r.domain, 'provenance', r.provenance, 'publication', r.publication,
            'status', r.status, 'failed_step', r.failed_step, 'error_code', r.error_code,
            'replaces_route_id', r.replaces_route_id, 'replaced_by_route_id', r.replaced_by_route_id,
            'replacement_step', r.replacement_step, 'target_set_step', r.target_set_step,
            'target', json_extract(targets.data, '$[0]'), 'targets', json(targets.data),
            'process_id', p.process_id, 'upstream', p.upstream,
            'analytics_instance_id', a.instance_id, 'web_root', r.web_root
         )
         from routes r
         join (select json_group_array(json_object('id',id,'instance_id',instance_id,'position',position)) data
             from (select id, instance_id, position from route_targets where route_id = ? order by position,id)) targets
         left join route_custom_proxies p on p.route_id = r.id
         left join route_analytics_trackings a on a.route_id = r.id
         where r.id = ?",
    )
    .bind(if created { "route.created" } else { "route.updated" })
    .bind(route)
    .bind(route)
    .statement()
    .await?;
    Ok(())
}

pub(crate) async fn stage_deletion(tx: &mut AnyTransaction<'_>, route: i64) -> laravel::Result<()> {
    if crate::broadcast_stage::enabled() {
        tx.query(
            "insert into rust_broadcast_outbox(event, channel, snapshot)
             select 'route.deleted', 'orbit', json_object('id',id,'domain',domain)
             from routes where id = ?",
        )
        .bind(route)
        .statement()
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn route_record_preserves_target_order_and_transaction_boundary() -> laravel::Result<()> {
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
            for schema in [
                "create table routes (id integer, kind text, project_id integer, node_id integer,
                    cluster_id integer, generation_basis_node_id integer, domain text, provenance text, publication text,
                    status text, failed_step text, error_code text, replaces_route_id integer, replaced_by_route_id integer,
                    replacement_step text, target_set_step text, web_root text)",
                "create table route_targets (route_id integer,id integer, instance_id integer, position integer)",
                "create table route_custom_proxies (route_id integer, process_id integer, upstream text)",
                "create table route_analytics_trackings (route_id integer, instance_id integer)",
                "create table rust_broadcast_outbox (event text, channel text, snapshot text)",
                "insert into routes (id,kind,domain,provenance,publication,status)
                    values (2,'app','example.orbit','explicit','private','pending')",
                "insert into route_targets values (2,4,8,1), (2,9,7,0), (2,3,6,0)",
            ] {
                db.query(schema).statement().await?;
            }

            let mut tx = db.begin().await?;
            stage_snapshot(&mut tx, 2, true).await?;
            tx.rollback().await?;
            assert_eq!(db.query("select count(*) from rust_broadcast_outbox").scalar::<i64>().await?, Some(0));

            let mut tx = db.begin().await?;
            stage_snapshot(&mut tx, 2, false).await?;
            tx.commit().await?;
            let snapshot = db.query("select snapshot from rust_broadcast_outbox where event='route.updated' and channel='orbit'")
                .scalar::<String>().await?.expect("committed snapshot");
            let data: Value = serde_json::from_str(&snapshot).expect("Route DTO JSON");
            assert_eq!(data["target"], json!({"id":3,"instance_id":6,"position":0}));
            assert_eq!(data["targets"], json!([
                {"id":3,"instance_id":6,"position":0},
                {"id":9,"instance_id":7,"position":0},
                {"id":4,"instance_id":8,"position":1}
            ]));
            assert_eq!(data["process_id"], Value::Null);
            assert_eq!(data["status"], "pending");
            Ok(())
        }).await
    }
}
