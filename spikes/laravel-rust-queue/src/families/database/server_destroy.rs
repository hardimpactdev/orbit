use std::net::SocketAddr;

use laravel::{
    axum::{
        Extension,
        extract::{ConnectInfo, Path},
        http::{HeaderMap, StatusCode},
        response::Response,
    },
    db::AnyTransaction,
    routing::Routing,
};
use serde_json::json;

use super::server_create::{accepted, authorize, blocked, key, missing, reject, replay, server};
use crate::{
    activity_http::{self, gateway_db},
    engine, firewall,
    firewall_ingress::PhpIngress,
};

const KIND: &str = "database_server.destroy";

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.delete("/v1/database-servers/{slug}", admit);
    });
}

async fn admit(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
) -> Response {
    let request = activity_http::request_id(&headers);
    activity_http::gateway_response(KIND, &request, async {
        if let Some(denied) = authorize(peer).await? {
            return Ok(denied);
        }
        let writer = engine::WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        // Obtain the SQLite write reservation before checking replay and dependents.
        tx.query("update database_servers set id=id where 0").statement().await?;
        if let Some(answer) = replay(&mut tx, KIND, &headers, &ingress, &request).await? {
            return Ok(answer);
        }
        let Some(server) = server(&mut tx, &slug).await? else { return Ok(missing()) };
        if tx.query("select id from database_connections where database_server_id=? limit 1")
            .bind(server.id).scalar::<i64>().await?.is_some() {
            return Ok(reject(StatusCode::CONFLICT, "database.server_in_use",
                "The server still holds databases. Destroy their connections first."));
        }
        if let Some(kind) = tx.query("select kind from operations where target_type='database_server'
             and target_id=? and status in ('queued','running','waiting')
             and kind in ('database_server.create','database_server.destroy') order by id limit 1")
            .bind(server.id).scalar::<String>().await? {
            return Ok(reject(StatusCode::CONFLICT, "database.server_busy", pending_message(&kind)));
        }
        if let Some(process) = server.process_id {
            if tx.query("select id from operations where lock_key=? and status in ('queued','running','waiting') limit 1")
                .bind(format!("process:{process}")).scalar::<i64>().await?.is_some() {
                return Ok(reject(StatusCode::CONFLICT, "operation.target_busy",
                    "An engine run holds a Process this removal would delete."));
            }
            tx.rollback().await?;
            drop(writer);
            return Ok(blocked(server.node_id, &["docker.container.read", "docker.container.ensure"],
                "authoritative Docker absence and deletion fenced by recorded ownership and exact container ID").await);
        }
        if tx.query("select id from operations where lock_key=? and status in ('queued','running','waiting') limit 1")
            .bind(format!("database_server:{}", server.id)).scalar::<i64>().await?.is_some() {
            return Ok(reject(StatusCode::CONFLICT, "operation.target_busy", "Another Operation owns this target."));
        }
        let operation = remove_record(&mut tx, server.id, server.node_id, &request, key(&headers, &ingress)).await?;
        let data = firewall::operation_data(&mut tx, operation, false).await?;
        tx.commit().await?;
        Ok(accepted(data, &request))
    }.await)
}

fn pending_message(kind: &str) -> &'static str {
    if kind == "database_server.create" {
        "The server has an unfinished create intent."
    } else {
        "The server has an unfinished removal intent."
    }
}

async fn remove_record(
    tx: &mut AnyTransaction<'_>,
    server: i64,
    node: i64,
    request: &str,
    keyed: Option<(&str, &str)>,
) -> laravel::Result<i64> {
    let now = laravel::time::Timestamp::now()
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string();
    let input = json!({"server_id":server,"process_id":null,"container":null});
    let result = json!({"backend":"absent"});
    let operation = tx.query("insert into operations
        (operation_version, kind, target_type, target_id, node_id, input, state, result, status, sequence, attempts,
         triggered_by, request_id, idempotency_key, idempotency_fingerprint, started_at, finished_at, created_at, updated_at)
        values (1,?,'database_server',?,?,?,'[]',?,'succeeded',2,0,'operator',?,?,?,?,?,?,?) returning id")
        .bind(KIND).bind(server).bind(node).bind(input.to_string()).bind(result.to_string()).bind(request)
        .bind(keyed.map(|(key, _)| key)).bind(keyed.map(|(_, digest)| digest))
        .bind(&now).bind(&now).bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| laravel::abort_with(500, "database removal operation vanished"))?;
    let deleted = tx
        .query("delete from database_servers where id=? and process_id is null")
        .bind(server)
        .statement()
        .await?;
    if deleted.rows_affected() != 1 {
        return Err(laravel::abort_with(
            500,
            "database server changed during record removal",
        ));
    }
    Ok(operation)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn record_removal_and_keyed_receipt_commit_together() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let uri = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(uri),
                );
            })
            .try_create()
            .unwrap();
        app.scope(async || {
            let conn = gateway_db().unwrap();
            conn.query("create table database_servers (id integer primary key, process_id integer)")
                .statement().await.unwrap();
            conn.query("create table operations (
                id integer primary key, operation_version integer, kind text, target_type text, target_id integer,
                node_id integer, input text, state text, result text, status text, sequence integer, attempts integer,
                triggered_by text, request_id text, idempotency_key text, idempotency_fingerprint text,
                started_at text, finished_at text, created_at text, updated_at text)")
                .statement().await.unwrap();
            conn.query("insert into database_servers values (1,null), (2,9)").statement().await.unwrap();

            let mut tx = conn.begin().await.unwrap();
            let id = remove_record(&mut tx, 1, 3, "request", Some(("key", "digest"))).await.unwrap();
            tx.commit().await.unwrap();
            assert_eq!(conn.query("select id from database_servers where id=1").scalar::<i64>().await.unwrap(), None);
            assert_eq!(conn.query("select sequence from operations where id=? and status='succeeded'
                and idempotency_key='key' and idempotency_fingerprint='digest' and result=?")
                .bind(id).bind(json!({"backend":"absent"}).to_string()).scalar::<i64>().await.unwrap(), Some(2));

            let mut tx = conn.begin().await.unwrap();
            assert!(remove_record(&mut tx, 2, 3, "request", None).await.is_err());
            tx.rollback().await.unwrap();
            assert_eq!(conn.query("select count(*) from operations").scalar::<i64>().await.unwrap(), Some(1));
            assert_eq!(conn.query("select process_id from database_servers where id=2").scalar::<i64>().await.unwrap(), Some(9));
        }).await;
    }

    #[test]
    fn pending_server_intents_keep_distinct_stock_messages() {
        assert_eq!(
            pending_message("database_server.create"),
            "The server has an unfinished create intent."
        );
        assert_eq!(
            pending_message(KIND),
            "The server has an unfinished removal intent."
        );
    }
}
