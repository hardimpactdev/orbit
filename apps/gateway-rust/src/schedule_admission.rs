//! Resolve the serving Node for a Schedule operation from the public target.

pub mod broadcast;
pub(crate) mod change_lock;
pub mod container;
pub mod container_operation;
pub(crate) mod create_target;
pub(crate) mod destroy_target;
pub(crate) mod disable_target;
pub(crate) mod enable_target;
pub mod native_record;
pub mod request;
pub(crate) mod run_target;
pub mod trigger;
pub use crate::schedule_material::{Identity as MaterialIdentity, put as put_material};

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};

use crate::activity_http::{Answer, NodeRow, allows_serving, error};

#[derive(laravel::db::FromRow)]
struct Owner {
    target_type: String,
    target_id: i64,
}

pub async fn check(
    tx: &mut AnyTransaction<'_>,
    caller: &NodeRow,
    schedule: Option<&str>,
    destroy_key: Option<&str>,
    input: &Value,
) -> laravel::Result<Result<(), Answer>> {
    let owner = if let Some(schedule) = schedule {
        let owner = tx
            .query("select target_type,target_id from schedules where id=?")
            .bind(schedule)
            .select_one_as::<Owner>()
            .await?;
        if owner.is_none() {
            let Some(key) = destroy_key else {
                return Ok(Err(not_found()));
            };
            let node = tx.query(
                "select node_id from operations where kind='schedule.destroy' and idempotency_key=?
                   and json_type(input,'$.caller_node_id')='integer'
                   and json_extract(input,'$.caller_node_id')=?
                   and json_extract(input,'$.id')=?",
            )
            .bind(key)
            .bind(caller.id)
            .bind(schedule)
            .scalar::<i64>()
            .await?;
            return match node {
                Some(node) => check_node(tx, caller, node).await,
                None => Ok(Err(not_found())),
            };
        }
        owner
    } else {
        positive_id(&input["target_id"]).and_then(|target_id| {
            let target_type = match input["target_type"].as_str()? {
                "node" => r"App\Models\Node",
                "instance" => "instance",
                _ => return None,
            };
            Some(Owner {
                target_type: target_type.to_owned(),
                target_id,
            })
        })
    };

    let Some(owner) = owner else {
        // The FormRequest reports missing or malformed create target fields.
        return Ok(Ok(()));
    };
    let node = match owner.target_type.as_str() {
        r"App\Models\Node" => owner.target_id,
        "instance" => {
            let node = tx
                .query("select node_id from instances where id=?")
                .bind(owner.target_id)
                .scalar::<i64>()
                .await?;
            let Some(node) = node else {
                return Ok(Err(not_found()));
            };
            node
        }
        _ => return Ok(Ok(())),
    };
    check_node(tx, caller, node).await
}

async fn check_node(
    tx: &mut AnyTransaction<'_>,
    caller: &NodeRow,
    node: i64,
) -> laravel::Result<Result<(), Answer>> {
    let node = tx
        .query("select id,name from nodes where id=?")
        .bind(node)
        .select_one_as::<NodeRow>()
        .await?;
    let Some(node) = node else {
        return Ok(Err(not_found()));
    };
    if allows_serving(caller.id, node.id).await? {
        return Ok(Ok(()));
    }
    Ok(Err(error(
        StatusCode::FORBIDDEN,
        "node_access.required",
        "Node access is required.",
        json!({
            "consumer_node": {"id": caller.id, "name": caller.name},
            "serving_node": {"id": node.id, "name": node.name},
        }),
    )))
}

fn positive_id(value: &Value) -> Option<i64> {
    if let Some(id) = value.as_i64() {
        return (id > 0).then_some(id);
    }
    let text = value.as_str()?;
    if !text
        .as_bytes()
        .first()
        .is_some_and(|b| matches!(b, b'1'..=b'9'))
        || !text.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    text.parse().ok()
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
    async fn stored_and_removed_schedule_access_uses_the_bound_owner() -> laravel::Result<()> {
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
                "create table nodes (id integer primary key,name text,status text)",
                "create table node_roles (node_id integer,role text,status text)",
                "create table node_access (consumer_node_id integer,serving_node_id integer)",
                "create table settings (value text,scope_type text,scope_id integer,key text,is_secret integer)",
                "create table instances (id integer primary key,node_id integer)",
                "create table schedules (id text primary key,target_type text,target_id integer,host_node_id integer)",
                "create table operations (kind text,idempotency_key text,node_id integer,input text)",
                "insert into nodes values (1,'caller','active'),(2,'owner','active'),(3,'old-host','active')",
                "insert into node_access values (1,3)",
                "insert into instances values (4,2)",
                "insert into schedules values ('live','instance',4,3)",
                r#"insert into operations values ('schedule.destroy','removed-key',3,'{"id":"removed","caller_node_id":1}')"#,
            ] {
                db.query(sql).statement().await?;
            }
            let caller = NodeRow { id: 1, name: "caller".to_owned() };
            let mut tx = db.begin().await?;
            let denied = check(&mut tx, &caller, Some("live"), None, &Value::Null)
                .await?
                .unwrap_err();
            assert_eq!(denied.0, StatusCode::FORBIDDEN);
            assert_eq!(denied.1["error"]["details"]["serving_node"]["id"], 2);
            assert!(check(&mut tx, &caller, Some("removed"), Some("removed-key"), &Value::Null)
                .await?
                .is_ok());
            let missing = check(&mut tx, &caller, Some("another"), Some("removed-key"), &Value::Null)
                .await?
                .unwrap_err();
            assert_eq!(missing.0, StatusCode::NOT_FOUND);
            Ok(())
        })
        .await
    }

    #[test]
    fn schedule_access_matches_php_positive_integer_resolution() {
        for value in [json!(17), json!("17")] {
            assert_eq!(positive_id(&value), Some(17));
        }
        for value in [
            json!(0),
            json!(-1),
            json!(1.0),
            json!(true),
            json!("01"),
            json!("+1"),
            json!(" 1"),
            json!("9223372036854775808"),
        ] {
            assert_eq!(positive_id(&value), None);
        }
    }
}
