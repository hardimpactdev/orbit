//! Freeze the setup list and its execution placement for the existing setup workflow.

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::activity_http::{Answer, error};

#[derive(laravel::db::FromRow)]
struct Checkout {
    project: i64,
    status: String,
    path: String,
    user: String,
    seed_path: Option<String>,
    seed_commit: Option<String>,
    runtime: bool,
    development: bool,
    production: bool,
}

#[derive(laravel::db::FromRow)]
struct Step {
    name: String,
    command: String,
    timeout_seconds: i64,
}

pub(super) async fn capture(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    node: i64,
) -> laravel::Result<Result<Value, Answer>> {
    capture_for(tx, instance, node, "active").await
}

/// A registration owns the reserved host checkout before it starts its embedded setup list.
#[allow(
    dead_code,
    reason = "The registration admission freezes its setup list"
)]
pub(super) async fn capture_registration(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    node: i64,
) -> laravel::Result<Result<Value, Answer>> {
    capture_for(tx, instance, node, "reserved").await
}

async fn capture_for(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    node: i64,
    required_status: &str,
) -> laravel::Result<Result<Value, Answer>> {
    let Some(checkout) = tx.query("select i.project_id as project, i.status, i.checkout_path as path, n.user,
        i.seed_path, i.seed_commit, exists(select 1 from instance_runtimes where instance_id=i.id) as runtime,
        (not exists(select 1 from node_roles where node_id=n.id and role='app-prod')
            and (exists(select 1 from node_roles where node_id=n.id and role='app-dev')
                or (coalesce(json_extract(n.settings,'$.ci.places'),0)>0 and exists(
                    select 1 from node_roles where node_id=n.id and role='ci-runner' and status<>'removing')))) as development,
        (exists(select 1 from node_roles where node_id=n.id and role='app-prod')
            and not exists(select 1 from node_roles where node_id=n.id and role='app-dev')) as production
        from instances i join nodes n on i.node_id=n.id where i.id=? and i.node_id=?")
        .bind(instance).bind(node).select_one_as::<Checkout>().await?
    else {
        return Ok(Err(error(StatusCode::NOT_FOUND, "http.404", "Resource not found.", json!({}))));
    };
    if checkout.runtime {
        return Ok(Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "operation.kind_unavailable",
            "This command does not reach an Instance in a container yet.",
            json!({}),
        )));
    }
    if checkout.production || checkout.status != required_status {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "instance.setup_unavailable",
            "Setup requires an active development Instance.",
            json!({}),
        )));
    }
    if !checkout.development
        || !crate::families::instance_fleet::valid_setup_checkout(&checkout.path, &checkout.user)
    {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "instance.step_not_admitted",
            "The step execution account and checkout must be admitted non-root paths.",
            json!({}),
        )));
    }
    let steps = tx
        .query(
            "select name, command, timeout_seconds from project_lifecycle_steps
            where project_id=? and phase='setup' order by position",
        )
        .bind(checkout.project)
        .select_as::<Step>()
        .await?;
    Ok(Ok(intent(instance, checkout, &steps)))
}

fn intent(instance: i64, checkout: Checkout, steps: &[Step]) -> Value {
    // PHP fingerprints LifecycleStep's public properties in declaration order.
    let configuration: Vec<String> = steps
        .iter()
        .map(|step| {
            format!(
                r#"{{"name":{},"command":{},"timeoutSeconds":{}}}"#,
                crate::php_json::encode(&json!(step.name)),
                crate::php_json::encode(&json!(step.command)),
                step.timeout_seconds
            )
        })
        .collect();
    let digest = hex::encode(Sha256::digest(format!("[{}]", configuration.join(","))));
    let distinct_seed = checkout.seed_path.as_deref() != Some(&checkout.path);
    let summary: Vec<Value> = steps.iter().map(|step| json!({"name": step.name,
        "command_digest": hex::encode(Sha256::digest(&step.command)), "timeout_seconds": step.timeout_seconds})).collect();
    json!({
        "instance_id": instance,
        "project_id": checkout.project,
        "source": "project",
        "list": "setup",
        "environment": "development",
        "configuration_digest": digest,
        "execution": {
            "variant": "checkout", "user": checkout.user, "directory": checkout.path,
            "seed_path": checkout.seed_path.filter(|_| distinct_seed).unwrap_or_default(),
            "seed_commit": checkout.seed_commit.filter(|_| distinct_seed).unwrap_or_default(),
        },
        "steps": summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_freezes_the_php_digest_without_persisting_commands() {
        let checkout = Checkout {
            project: 6,
            status: String::from("active"),
            path: "/home/orbit/site".into(),
            user: "orbit".into(),
            seed_path: Some("/home/orbit/site".into()),
            seed_commit: Some("commit".into()),
            runtime: false,
            development: true,
            production: false,
        };
        let step = Step {
            name: "build".into(),
            command: "echo /app".into(),
            timeout_seconds: 9,
        };
        let input = intent(4, checkout, &[step]);
        assert_eq!(
            input["configuration_digest"],
            "8763fb3f9a8b795042e9c0b72c29af0777bb7ff46da9297ef471f5ba0d030c37"
        );
        assert_eq!(input["steps"][0]["timeout_seconds"], 9);
        assert!(input["steps"][0].get("command").is_none());
        assert_eq!(input["execution"]["seed_commit"], "");
    }
}
