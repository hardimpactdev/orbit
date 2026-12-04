//! Readiness of the project's default Instance before clone admission.

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::json;

use crate::activity_http::{Answer, error};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ReadyDefault {
    pub(crate) instance_id: i64,
    pub(crate) node_id: i64,
    pub(crate) runtime_id: i64,
    pub(crate) seed_commit: String,
}

#[derive(laravel::db::FromRow)]
struct DefaultRow {
    slug: String,
    instance_id: Option<i64>,
    node_id: Option<i64>,
    status: Option<String>,
    runtime_id: Option<i64>,
    seed_commit: Option<String>,
    inner_volume: Option<String>,
    seed_agent_digest: Option<String>,
}

/// Conn's default-Instance checks run before its access check. The caller supplies the list
/// of reachable Nodes and continues with Conn's source, placement, and runtime checks.
#[allow(dead_code, reason = "Called from the dependent Conn branch")]
pub(crate) async fn default_for_conn(
    tx: &mut AnyTransaction<'_>,
    project: i64,
    reachable_nodes: &[i64],
) -> laravel::Result<Result<ReadyDefault, Answer>> {
    let Some(row) = load(tx, project).await? else {
        return Ok(Err(project_missing()));
    };
    let ready = match shared_readiness(&row, true) {
        Ok(ready) => ready,
        Err(refusal) => return Ok(Err(refusal)),
    };
    if !reachable_nodes.contains(&ready.node_id) {
        return Ok(Err(error(
            StatusCode::FORBIDDEN,
            "node_access.required",
            "Grant this device node access to the Node that hosts the default Instance.",
            json!({}),
        )));
    }
    Ok(Ok(ready))
}

/// Check clone readiness under the caller's admission transaction, including the paired seed
/// and its agent manifest. On a stale agent manifest, the caller owns scheduling the refresh.
#[allow(
    dead_code,
    reason = "Called from dependent Instance admission and clone consumers"
)]
pub(crate) async fn ready_default(
    tx: &mut AnyTransaction<'_>,
    project: i64,
    wanted_agent_digest: Option<&str>,
) -> laravel::Result<Result<ReadyDefault, Answer>> {
    let Some(row) = load(tx, project).await? else {
        return Ok(Err(project_missing()));
    };
    let ready = match shared_readiness(&row, false) {
        Ok(ready) => ready,
        Err(refusal) => return Ok(Err(refusal)),
    };
    if row.inner_volume.is_some()
        && tx.query(
            "select id from operations where kind='instance.deploy' and target_type='instance'
             and target_id=? and status not in ('succeeded','failed','cancelled','interrupted') limit 1",
        )
        .bind(ready.instance_id)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Err(conflict(
            "instance.default_seed_in_flight",
            "The Project's default is retaking its seed in a deployment; create the clone when that deployment ends.",
        )));
    }
    if !row
        .seed_agent_digest
        .as_deref()
        .is_some_and(|recorded| wanted_agent_digest.is_none_or(|wanted| wanted == recorded))
    {
        return Ok(Err(conflict(
            "instance.default_seed_in_flight",
            "The Project's default is bringing its seed to the current agent instructions; create the clone when that refresh ends.",
        )));
    }
    Ok(Ok(ready))
}

async fn load(tx: &mut AnyTransaction<'_>, project: i64) -> laravel::Result<Option<DefaultRow>> {
    tx.query(
        "select p.slug, i.id as instance_id, i.node_id, i.status,
                r.id as runtime_id, r.seed_commit, r.inner_volume, r.seed_agent_digest
         from projects p
         left join instances i on i.project_id=p.id and i.name='default'
         left join instance_runtimes r on r.instance_id=i.id
         where p.id=? order by i.id limit 1",
    )
    .bind(project)
    .select_one_as()
    .await
}

fn shared_readiness(row: &DefaultRow, for_conn: bool) -> Result<ReadyDefault, Answer> {
    let missing = |message| conflict("instance.default_missing", message);
    let no_default = || {
        format!(
            "Project [{}] has no default Instance in a container that is active and has a seed snapshot.",
            row.slug,
        )
    };
    let no_seed =
        "The Project's default Instance has no seed snapshot yet: finish its create first.";
    let (Some(instance_id), Some(node_id)) = (row.instance_id, row.node_id) else {
        return Err(if for_conn {
            missing("Create this Project's default Instance with instance:create.")
        } else {
            missing(&no_default())
        });
    };
    let Some(runtime_id) = row.runtime_id else {
        return Err(if for_conn {
            missing("Move this Project's default Instance into a container with instance:migrate.")
        } else {
            missing(&no_default())
        });
    };
    if row.status.as_deref() != Some("active") {
        return Err(missing(if for_conn {
            "Finish or repair this Project's default Instance before starting a thread."
        } else {
            no_seed
        }));
    }
    let seed_commit = row.seed_commit.clone().ok_or_else(|| {
        missing(if for_conn {
            "Deploy this Project's default Instance to create a seed snapshot."
        } else {
            no_seed
        })
    })?;
    Ok(ReadyDefault {
        instance_id,
        node_id,
        runtime_id,
        seed_commit,
    })
}

fn project_missing() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!({}),
    )
}

fn conflict(code: &'static str, message: &str) -> Answer {
    error(StatusCode::CONFLICT, code, message, json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity_http::gateway_db;

    #[tokio::test]
    async fn conn_checks_seed_before_access_and_clone_checks_the_pair_and_manifest()
    -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let application = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        application.scope(async || {
            let db = gateway_db()?;
            for sql in [
                "create table projects(id integer, slug text)",
                "create table instances(id integer, project_id integer, node_id integer, name text, status text)",
                "create table instance_runtimes(id integer, instance_id integer, seed_commit text, inner_volume text, seed_agent_digest text)",
                "create table operations(id integer, kind text, target_type text, target_id integer, status text)",
                "insert into projects values (1,'demo')",
                "insert into instances values (2,1,7,'other','active')",
            ] {
                db.query(sql).statement().await?;
            }
            let mut tx = db.begin().await?;
            let default_error = default_for_conn(&mut tx, 1, &[]).await?.unwrap_err();
            assert_eq!(default_error.1["error"]["message"], "Create this Project's default Instance with instance:create.");
            tx.query("insert into instances values (3,1,7,'default','reserved')").statement().await?;
            let host_error = default_for_conn(&mut tx, 1, &[]).await?.unwrap_err();
            assert_eq!(host_error.1["error"]["message"], "Move this Project's default Instance into a container with instance:migrate.");
            tx.query("insert into instance_runtimes values (4,3,null,'inner-3','recorded')").statement().await?;
            let inactive = default_for_conn(&mut tx, 1, &[]).await?.unwrap_err();
            assert_eq!(inactive.1["error"]["message"], "Finish or repair this Project's default Instance before starting a thread.");
            tx.query("update instances set status='active' where id=3").statement().await?;
            let unseeded = default_for_conn(&mut tx, 1, &[]).await?.unwrap_err();
            assert_eq!(unseeded.1["error"]["message"], "Deploy this Project's default Instance to create a seed snapshot.");
            tx.query("update instance_runtimes set seed_commit='fixture-seed' where id=4").statement().await?;
            let denied = default_for_conn(&mut tx, 1, &[]).await?.unwrap_err();
            assert_eq!(denied.0, StatusCode::FORBIDDEN);
            assert_eq!(denied.1["error"]["code"], "node_access.required");
            assert_eq!(denied.1["error"]["details"], json!({}));

            let expected = ReadyDefault { instance_id: 3, node_id: 7, runtime_id: 4, seed_commit: "fixture-seed".into() };
            tx.query("insert into operations values (1,'instance.deploy','instance',3,'running')").statement().await?;
            assert_eq!(default_for_conn(&mut tx, 1, &[7]).await?.unwrap(), expected);
            let retaking = ready_default(&mut tx, 1, Some("different")).await?.unwrap_err();
            assert_eq!(retaking.1["error"]["message"],
                "The Project's default is retaking its seed in a deployment; create the clone when that deployment ends.");
            tx.query("update operations set status='succeeded'").statement().await?;
            let stale = ready_default(&mut tx, 1, Some("different")).await?.unwrap_err();
            assert_eq!(stale.1["error"]["code"], "instance.default_seed_in_flight");
            assert_eq!(ready_default(&mut tx, 1, Some("recorded")).await?.unwrap(), expected);

            tx.query("update instance_runtimes set inner_volume=null where id=4").statement().await?;
            tx.query("update operations set status='running'").statement().await?;
            assert_eq!(ready_default(&mut tx, 1, None).await?.unwrap(), expected);
            tx.query("update instance_runtimes set seed_agent_digest=null where id=4").statement().await?;
            assert_eq!(ready_default(&mut tx, 1, None).await?.unwrap_err().1["error"]["code"], "instance.default_seed_in_flight");
            tx.rollback().await
        }).await
    }

    #[tokio::test]
    async fn conn_alias_requires_the_model_guard_and_a_supported_instance_recipe()
    -> laravel::Result<()> {
        use crate::families::conn_tasks::conn::public::readiness::{instance_recipe, qualify};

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
                "create table projects (id integer primary key, slug text, type text, source_access text, default_branch text,
                    root text, repository_url text, source_profile_error text, php_version text)",
                "insert into projects values (1,'fixture','node-package','github_app','main','.','https://github.com/orbit/fixture',null,null)",
                "create table nodes (id integer primary key, status text, platform text)",
                "insert into nodes values (2,'active','linux'), (3,'active','linux')",
                "create table node_roles (node_id integer, role text, status text)",
                "insert into node_roles values (2,'app-dev','active')",
                "create table settings (scope_type text, scope_id integer, key text, value text, is_secret integer)",
                "insert into settings values ('gateway',0,'ai_router.enabled','1',0), ('gateway',0,'ai_router.node_id','3',0)",
                "create table operations (id integer primary key, node_id integer, kind text, status text, input text)",
                r#"insert into operations values
                    (1,3,'ai_router.task_guard','succeeded','{"intent":{"state":"present"}}'),
                    (2,3,'ai_router.model_forwarder','succeeded','{"intent":{"state":"absent"}}'),
                    (3,3,'ai_router.task_guard','failed','{"intent":{"state":"present"}}')"#,
            ] {
                db.query(statement).statement().await?;
            }
            let mut tx = db.begin().await?;
            assert_eq!(qualify(&mut tx, 1, 2).await?.unwrap().2, Some("ai_router.guard_missing"));
            tx.query("update operations set status = 'succeeded' where id = 3").statement().await?;
            tx.query("update projects set type = 'laravel-app', root = 'app', php_version = 'unsupported'").statement().await?;
            assert_eq!(qualify(&mut tx, 1, 2).await?.unwrap().2, Some("instance.host_unavailable"));
            let recipe = instance_recipe()?;
            let php = recipe["php"]["versions"].as_object().unwrap().keys().next().unwrap();
            tx.query("update projects set php_version = ?").bind(php.clone()).statement().await?;
            assert!(qualify(&mut tx, 1, 2).await?.is_none());
            Ok(())
        }).await
    }
}
