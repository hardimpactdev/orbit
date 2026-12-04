//! Admission guard for stopping a Process that serves recorded Instance endpoints.

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::json;

use crate::activity_http::{Answer, error};

#[derive(laravel::db::FromRow)]
struct Dependent {
    id: i64,
    project: String,
    name: String,
}

/// Evaluate the attachment set under the admission writer so a newly attached
/// Instance cannot lose its endpoint between this check and the Operation write.
pub async fn check(
    tx: &mut AnyTransaction<'_>,
    process: i64,
    name: &str,
    desired_running: bool,
) -> laravel::Result<Result<(), Answer>> {
    if !desired_running {
        return Ok(Ok(()));
    }
    let dependents = tx
        .query(
            "select distinct i.id, p.slug as project, i.name
             from instance_node_service_targets t
             join instances i on i.id=t.instance_id
             join projects p on p.id=i.project_id
             where t.process_id=? order by i.id",
        )
        .bind(process)
        .select_as::<Dependent>()
        .await?;
    if dependents.is_empty() {
        return Ok(Ok(()));
    }
    let instances: Vec<_> = dependents
        .into_iter()
        .map(|row| format!("Instance [{}/{}] (id {})", row.project, row.name, row.id))
        .collect();
    let message = format!(
        "Process [{name}] is attached to {}. Detach those Node service targets before stopping the Process or changing their TCP publication.",
        instances.join(", "),
    );
    Ok(Err(error(
        StatusCode::CONFLICT,
        "process.node_service_endpoint_in_use",
        &message,
        json!({}),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stop_names_each_dependent_instance_once() -> laravel::Result<()> {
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
                "create table projects (id integer primary key,slug text)",
                "create table instances (id integer primary key,project_id integer,name text)",
                "create table instance_node_service_targets (process_id integer,instance_id integer)",
                "insert into projects values (1,'app')",
                "insert into instances values (2,1,'default'),(8,1,'feature')",
                "insert into instance_node_service_targets values (3,8),(3,2),(3,2)",
            ] {
                db.query(sql).statement().await?;
            }
            let mut tx = db.begin().await?;
            let denied = check(&mut tx, 3, "mail", true).await?.unwrap_err();
            assert_eq!(denied.0, StatusCode::CONFLICT);
            assert_eq!(denied.1["error"]["details"], json!({}));
            assert_eq!(denied.2, Some("process.node_service_endpoint_in_use"));
            assert_eq!(
                denied.1["error"]["message"],
                "Process [mail] is attached to Instance [app/default] (id 2), Instance [app/feature] (id 8). Detach those Node service targets before stopping the Process or changing their TCP publication."
            );
            assert!(check(&mut tx, 3, "mail", false).await?.is_ok());
            assert!(check(&mut tx, 4, "other", true).await?.is_ok());
            Ok(())
        })
        .await
    }
}
