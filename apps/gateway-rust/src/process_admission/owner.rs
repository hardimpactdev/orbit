//! Serving Node resolution for authenticated Process admissions.

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::json;

use crate::activity_http::{Answer, NodeRow, error};

#[derive(laravel::db::FromRow)]
struct Owner {
    owner_type: String,
    owner_id: i64,
    node: Option<i64>,
}

pub struct DestroyReceipt<'a> {
    pub key: &'a str,
    pub caller: i64,
}

/// Resolve the Node before checking access. A destroy retry can still address
/// its saved serving Node after the Process disappears, for its original caller.
pub async fn serving_node(
    tx: &mut AnyTransaction<'_>,
    process: i64,
    destroy: Option<DestroyReceipt<'_>>,
) -> laravel::Result<Result<NodeRow, Answer>> {
    let owner = tx
        .query(
            "select p.owner_type, p.owner_id, i.node_id as node
         from processes p left join instances i on p.owner_type='instance' and i.id=p.owner_id
         where p.id=?",
        )
        .bind(process)
        .select_one_as::<Owner>()
        .await?;
    let node = match owner {
        Some(owner) => match owner.owner_type.as_str() {
            "instance" => owner.node,
            r"App\Models\Node" => Some(owner.owner_id),
            _ => return Ok(Err(error(StatusCode::CONFLICT, "process.target_unsupported",
                "The Process owner is not a supported Instance or Node.", json!({})))),
        },
        None => match destroy {
            Some(receipt) => tx.query(
                "select node_id from operations where kind='process.destroy' and idempotency_key=?
                   and json_type(input,'$.process_id')='integer' and json_extract(input,'$.process_id')=?
                   and json_type(input,'$.caller_node_id')='integer' and json_extract(input,'$.caller_node_id')=?",
            ).bind(receipt.key).bind(process).bind(receipt.caller).scalar::<i64>().await?,
            None => None,
        },
    };
    let found = match node {
        Some(node) => {
            tx.query("select id, name from nodes where id=?")
                .bind(node)
                .select_one_as::<NodeRow>()
                .await?
        }
        None => None,
    };
    Ok(found.ok_or_else(|| {
        error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn resolves_current_placement_and_limits_destroy_replay_to_its_caller()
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
                "create table processes (id integer primary key,owner_type text,owner_id integer)",
                "create table instances (id integer,node_id integer)",
                "create table nodes (id integer,name text)",
                "create table operations (kind text,idempotency_key text,node_id integer,input text)",
                "insert into nodes values (1,'first'), (2,'second')",
                "insert into instances values (5,2)",
                r"insert into processes values (6,'instance',5), (7,'App\Models\Node',1), (8,'unknown',1)",
                r#"insert into operations values ('process.destroy','key',1,'{"process_id":9,"caller_node_id":2}')"#,
            ] {
                db.query(sql).statement().await?;
            }
            let mut tx = db.begin().await?;
            assert_eq!(serving_node(&mut tx, 6, None).await?.unwrap().id, 2);
            assert_eq!(serving_node(&mut tx, 7, None).await?.unwrap().id, 1);
            let unsupported = serving_node(&mut tx, 8, None).await?.err().unwrap();
            assert_eq!(unsupported.2, Some("process.target_unsupported"));
            let owner = serving_node(&mut tx, 9, Some(DestroyReceipt { key: "key", caller: 2 })).await?;
            assert_eq!(owner.unwrap().id, 1);
            let denied = serving_node(&mut tx, 9, Some(DestroyReceipt { key: "key", caller: 1 })).await?;
            assert_eq!(denied.err().unwrap().0, StatusCode::NOT_FOUND);
            Ok(())
        })
        .await
    }
}
