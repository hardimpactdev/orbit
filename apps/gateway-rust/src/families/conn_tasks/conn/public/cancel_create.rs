//! Recovery projection for a Conn clone create cancelled before it starts.
use laravel::db::AnyTransaction;
use serde_json::{Value, json};

#[derive(laravel::db::FromRow)]
struct Create {
    target_id: i64,
    node_id: Option<i64>,
    input: String,
    result: Option<String>,
}

pub(super) async fn recover(
    tx: &mut AnyTransaction<'_>,
    id: i64,
) -> laravel::Result<Option<Value>> {
    let row = tx
        .query(
            "select target_id, node_id, input, result from operations
        where id = ? and kind = 'instance.create' and target_type = 'instance'",
        )
        .bind(id)
        .select_one_as::<Create>()
        .await?
        .ok_or_else(|| std::io::Error::other("Conn create cancellation lost its operation"))?;
    let input: Value = serde_json::from_str(&row.input)?;
    let provisioning = &input["direct_provisioning"];
    if !provisioning["container"].is_object() || provisioning["already_active"] == true {
        return Ok(None);
    }
    let Some(node) = row.node_id else {
        return Ok(None);
    };
    let (Some(project), Some(input_node), Some(name)) = (
        input["project_id"].as_i64(),
        input["node_id"].as_i64(),
        input["name"].as_str(),
    ) else {
        return Ok(None);
    };
    if input["instance_id"].as_i64() != Some(row.target_id) || input_node != node {
        return Ok(None);
    }
    let retained = tx
        .query(
            "select id from instances where id = ? and project_id = ? and node_id = ?
            and name = ? and source_prepare_id is ? and status in ('reserved', 'source_resolved')",
        )
        .bind(row.target_id)
        .bind(project)
        .bind(node)
        .bind(name)
        .bind(input["prepare_id"].as_str())
        .scalar::<i64>()
        .await?;
    if retained.is_none() {
        return Ok(None);
    }

    let available = name != "default"
        || tx
            .query(
                "select id from operations
        where id <> ? and kind = 'instance.create' and lock_key = ? limit 1",
            )
            .bind(id)
            .bind(format!("instance:{}", row.target_id))
            .scalar::<i64>()
            .await?
            .is_none();
    let mut destroy = json!({
        "command": "instance:destroy", "instance_id": row.target_id, "available": available,
        "options": {"yes": true, "force": true}
    });
    if !available {
        destroy["error_code"] = json!("operation.kind_unavailable");
        destroy["reason"] = json!("container_default_destroy_unavailable");
    }
    let mut result = row
        .result
        .as_deref()
        .map(serde_json::from_str::<Value>)
        .transpose()?
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    result["recovery"] = json!({
        "state": "retained_for_retry",
        "retry": {
            "command": "instance:create", "project_id": project, "node_id": node, "name": name,
            "reuse_original_options": true, "new_idempotency_key": true
        },
        "destroy": destroy
    });
    Ok(Some(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn recovery_names_only_the_still_matching_reservation() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let application = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        application.scope(async || {
            let db = crate::activity_http::gateway_db()?;
            for statement in [
                "create table instances (id integer primary key, project_id integer, node_id integer,
                    name text, source_prepare_id text, status text)",
                "create table operations (id integer primary key, kind text, target_type text, target_id integer,
                    node_id integer, input text, result text, lock_key text)",
                "insert into instances values (9,3,7,'clone','prepare-one','reserved')",
                r#"insert into operations values (4,'instance.create','instance',9,7,
                    '{"instance_id":9,"project_id":3,"node_id":7,"name":"clone","prepare_id":"prepare-one","direct_provisioning":{"container":{}}}',
                    '{"prior":"preserved"}','instance:9')"#,
            ] {
                db.query(statement).statement().await?;
            }
            let mut tx = db.begin().await?;
            let result = recover(&mut tx, 4).await?.expect("the original clone remains reserved");
            assert_eq!(result["prior"], "preserved");
            assert_eq!(result["recovery"]["retry"]["reuse_original_options"], true);
            assert_eq!(result["recovery"]["destroy"]["instance_id"], 9);
            assert_eq!(result["recovery"]["destroy"]["available"], true);
            tx.query("update instances set source_prepare_id = 'prepare-two' where id = 9").statement().await?;
            assert!(recover(&mut tx, 4).await?.is_none());
            Ok(())
        }).await
    }
}
