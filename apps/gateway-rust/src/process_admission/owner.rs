//! Serving Node resolution for authenticated Process admissions.

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};

use crate::activity_http::{Answer, NodeRow, allows_serving, error};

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
            r"select p.owner_type, p.owner_id, i.node_id as node
         from processes p left join instances i
           on p.owner_type in ('instance', 'App\Models\Instance') and i.id=p.owner_id
         where p.id=?",
        )
        .bind(process)
        .select_one_as::<Owner>()
        .await?;
    let node = match owner {
        Some(owner) => match owner.owner_type.as_str() {
            "instance" | r"App\Models\Instance" => owner.node,
            r"App\Models\Node" => Some(owner.owner_id),
            _ => {
                return Ok(Err(error(
                    StatusCode::CONFLICT,
                    "process.target_unsupported",
                    "The Process owner is not a supported Instance or Node.",
                    json!({}),
                )));
            }
        },
        None => match destroy {
            Some(receipt) => {
                tx.query(
                    "select node_id from operations where kind='process.destroy' and idempotency_key=?
                   and json_type(input,'$.process_id')='integer' and json_extract(input,'$.process_id')=?
                   and json_type(input,'$.caller_node_id')='integer' and json_extract(input,'$.caller_node_id')=?",
                )
                .bind(receipt.key)
                .bind(process)
                .bind(receipt.caller)
                .scalar::<i64>()
                .await?
            }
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
    Ok(found.ok_or_else(not_found))
}

/// Mirror `ServingNodeResolver::processOwning` for `POST /api/v1/processes`.
/// Returns `Ok(Ok(Some((node, resolved_instance_id))))` when a serving Node was
/// identified (with `resolved_instance_id` populated when a Route domain was
/// resolved), `Ok(Ok(None))` when no target could be identified yet (passing
/// through to validation), or `Ok(Err(answer))` for 404/409.
pub async fn serving_node_for_create(
    tx: &mut AnyTransaction<'_>,
    fields: &Value,
) -> laravel::Result<Result<Option<(NodeRow, Option<i64>)>, Answer>> {
    let Some(target_type) = fields.get("target_type").and_then(Value::as_str) else {
        return Ok(Ok(None));
    };
    let raw_id = fields.get("target_id");
    let mut target_id = raw_id.and_then(positive_integer);
    let mut resolved_instance_id = None;

    if target_type == "instance"
        && target_id.is_none()
        && let Some(selector) = raw_id.and_then(Value::as_str)
        && is_domain_selector(selector)
    {
        let rows: Vec<(i64, i64)> = tx
            .query(
                "select distinct i.id, i.node_id
                 from instances i
                 join node_roles r on r.node_id = i.node_id
                   and r.role = 'app-dev' and r.status = 'active'
                 join route_targets t on t.instance_id = i.id
                 join routes rt on rt.id = t.route_id and rt.domain = ?
                 limit 2",
            )
            .bind(selector)
            .select_as::<(i64, i64)>()
            .await?;
        if rows.len() > 1 {
            return Ok(Err(error(
                StatusCode::CONFLICT,
                "process.target_ambiguous",
                "The Route matches multiple development Instances.",
                json!({}),
            )));
        }
        let Some(&(instance_id, _)) = rows.first() else {
            return Ok(Err(not_found()));
        };
        target_id = Some(instance_id);
        resolved_instance_id = Some(instance_id);
    }

    let Some(target_id) = target_id else {
        return Ok(Ok(None));
    };

    let node_id = match target_type {
        "instance" => {
            tx.query("select node_id from instances where id=?")
                .bind(target_id)
                .scalar::<i64>()
                .await?
        }
        "node" => Some(target_id),
        _ => return Ok(Ok(None)),
    };
    let found = match node_id {
        Some(id) => {
            tx.query("select id, name from nodes where id=?")
                .bind(id)
                .select_one_as::<NodeRow>()
                .await?
        }
        None => None,
    };
    match found {
        Some(node) => Ok(Ok(Some((node, resolved_instance_id)))),
        None => Ok(Err(not_found())),
    }
}

/// Check caller access to a resolved serving Node, returning PHP's exact
/// `node_access.required` 403 envelope on refusal.
pub async fn require_access(
    caller: &NodeRow,
    serving: &NodeRow,
) -> laravel::Result<Result<(), Answer>> {
    if allows_serving(caller.id, serving.id).await? {
        return Ok(Ok(()));
    }
    Ok(Err(error(
        StatusCode::FORBIDDEN,
        "node_access.required",
        "Node access is required.",
        json!({
            "consumer_node": {"id": caller.id, "name": caller.name},
            "serving_node": {"id": serving.id, "name": serving.name},
        }),
    )))
}

fn positive_integer(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64().filter(|&id| id > 0),
        Value::String(s) => {
            let bytes = s.as_bytes();
            if bytes.is_empty()
                || !(b'1'..=b'9').contains(&bytes[0])
                || !bytes.iter().all(u8::is_ascii_digit)
            {
                return None;
            }
            s.parse::<i64>().ok().filter(|&id| id > 0)
        }
        _ => None,
    }
}

fn is_domain_selector(value: &str) -> bool {
    let Some((left, tld)) = value.rsplit_once('.') else {
        return false;
    };
    if left.is_empty() || tld.is_empty() {
        return false;
    }
    let alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let lb = left.as_bytes();
    alnum(lb[0])
        && alnum(lb[lb.len() - 1])
        && lb.iter().all(|&b| alnum(b) || b == b'.' || b == b'-')
        && tld.bytes().all(|b| alnum(b) || b == b'-')
}

pub(crate) fn not_found() -> Answer {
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
                "create table node_roles (node_id integer,role text,status text)",
                "create table routes (id integer,domain text)",
                "create table route_targets (route_id integer, instance_id integer)",
                "insert into routes values (1,'test.dev'),(2,'shared.dev')",
                "insert into node_roles values (2,'app-dev','active'),(1,'app-dev','failed')",
                "insert into instances values (6,1),(7,2)",
                "insert into route_targets values (1,5),(1,6),(2,5),(2,7)",
                "create table operations (kind text,idempotency_key text,node_id integer,input text)",
                "insert into nodes values (1,'first'), (2,'second')",
                "insert into instances values (5,2)",
                r"insert into processes values (6,'instance',5), (7,'App\Models\Node',1), (8,'unknown',1), (10,'App\Models\Instance',5)",
                r#"insert into operations values ('process.destroy','key',1,'{"process_id":9,"caller_node_id":2}')"#,
            ] {
                db.query(sql).statement().await?;
            }
            let mut tx = db.begin().await?;
            let selector = |domain| json!({"target_type":"instance","target_id":domain});
            let (node, id) = serving_node_for_create(&mut tx, &selector("test.dev")).await?.unwrap().unwrap();
            assert_eq!((node.id, id), (2, Some(5)));
            for (domain, status) in [("shared.dev", StatusCode::CONFLICT), ("missing.dev", StatusCode::NOT_FOUND)] {
                assert_eq!(serving_node_for_create(&mut tx, &selector(domain)).await?.err().unwrap().0, status);
            }
            assert_eq!(serving_node(&mut tx, 6, None).await?.unwrap().id, 2);
            assert_eq!(serving_node(&mut tx, 10, None).await?.unwrap().id, 2);
            assert_eq!(serving_node(&mut tx, 7, None).await?.unwrap().id, 1);
            let unsupported = serving_node(&mut tx, 8, None).await?.err().unwrap();
            assert_eq!(unsupported.2, Some("process.target_unsupported"));
            let owner = serving_node(&mut tx, 9, Some(DestroyReceipt { key: "key", caller: 2 })).await?;
            assert_eq!(owner.unwrap().id, 1);
            let denied = serving_node(&mut tx, 9, Some(DestroyReceipt { key: "key", caller: 1 })).await?;
            assert_eq!(denied.err().unwrap().0, StatusCode::NOT_FOUND);
            assert_eq!(
                serving_node_for_create(&mut tx, &json!({"target_type": "node", "target_id": 1}))
                    .await?
                    .unwrap()
                    .unwrap()
                    .0
                    .id,
                1
            );
            assert_eq!(
                serving_node_for_create(&mut tx, &json!({"target_type": "instance", "target_id": 5}))
                    .await?
                    .unwrap()
                    .unwrap()
                    .0
                    .id,
                2
            );
            assert!(
                serving_node_for_create(&mut tx, &json!({"target_type": "invalid"}))
                    .await?
                    .unwrap()
                    .is_none()
            );
            Ok(())
        })
        .await
    }
}
