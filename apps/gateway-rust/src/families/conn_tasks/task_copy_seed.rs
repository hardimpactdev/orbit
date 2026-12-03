//! Select the local default's seed or the matching Proof seed on a CI Node.

use laravel::{axum::http::StatusCode, db::AnyTransaction};

use crate::activity_http::{Answer, error};
use serde::Serialize;
use serde_json::json;

#[derive(laravel::db::FromRow)]
struct DefaultSeed {
    slug: String,
    instance: i64,
    node: i64,
    status: String,
    power: String,
    project: String,
    container: String,
    seed_commit: String,
    taken_at: Option<String>,
    inner_volume: Option<String>,
    idmap_size: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct CopySeed {
    pub default_instance: i64,
    pub source: String,
    pub snapshot: String,
    pub seed_commit: String,
    pub seed_taken_at: Option<String>,
    pub inner_volume: Option<String>,
    pub idmap_size: Option<i64>,
}

fn unavailable(message: &str) -> Answer {
    error(
        StatusCode::CONFLICT,
        "tasks.copy_source_unavailable",
        message,
        json!([]),
    )
}

/// Recheck copy seed placement under the writer after the default's live power
/// check. The asleep observation must also agree with the recorded sleep.
pub async fn select(
    tx: &mut AnyTransaction<'_>,
    project: i64,
    proof_project: i64,
    node: i64,
    observed_asleep: bool,
) -> laravel::Result<Result<CopySeed, Answer>> {
    let source = tx.query(
        "select p.slug,i.id as instance,i.node_id as node,i.status,r.power_state as power,r.incus_project as project,
                r.container_name as container,r.seed_commit,r.seed_taken_at as taken_at,r.inner_volume,r.idmap_size
         from projects p join instances i on i.project_id=p.id and i.name='default'
         join instance_runtimes r on r.instance_id=i.id and r.node_id=i.node_id
         where p.id=? and r.seed_commit is not null",
    ).bind(project).select_one_as::<DefaultSeed>().await?;
    let Some(source) = source else {
        let slug = tx
            .query("select slug from projects where id=?")
            .bind(project)
            .scalar::<String>()
            .await?;
        return Ok(Err(match slug {
            Some(slug) => missing_seed(&slug),
            None => error(
                StatusCode::NOT_FOUND,
                "http.404",
                "Resource not found.",
                json!([]),
            ),
        }));
    };
    let asleep = if observed_asleep && source.power == "stopped" {
        tx.query(
            "select status from operations where kind='instance.sleep' and target_type='instance'
            and target_id=? order by id desc limit 1",
        )
        .bind(source.instance)
        .scalar::<String>()
        .await?
        .as_deref()
            == Some("succeeded")
    } else {
        false
    };
    if source.status != "active" || !(source.power == "running" || asleep) {
        return Ok(Err(missing_seed(&source.slug)));
    }
    let (container, volume) = if node == source.node {
        (source.container, source.inner_volume)
    } else {
        let holder = if project == proof_project
            && source.project == "orbit-instances-nested"
            && source.taken_at.is_some()
        {
            tx.query(
                "select holder from proof_seeds where node_id=? and [commit]=?
                     and julianday(taken_at)=julianday(?)",
            )
            .bind(node)
            .bind(&source.seed_commit)
            .bind(source.taken_at.as_deref())
            .scalar::<String>()
            .await?
        } else {
            None
        };
        let Some(holder) = holder else {
            let name = tx
                .query("select name from nodes where id=?")
                .bind(node)
                .scalar::<String>()
                .await?;
            let Some(name) = name else {
                return Ok(Err(error(
                    StatusCode::NOT_FOUND,
                    "http.404",
                    "Resource not found.",
                    json!([]),
                )));
            };
            return Ok(Err(error(
                StatusCode::CONFLICT,
                "tasks.copy_source_unavailable",
                &format!("Node [{name}] holds no current seed of the default Instance to copy."),
                json!({"node_id":node}),
            )));
        };
        let inner = format!("{holder}-inner");
        (holder, Some(inner))
    };
    Ok(Ok(CopySeed {
        default_instance: source.instance,
        source: container,
        snapshot: format!("seed-{}", source.seed_commit),
        seed_commit: source.seed_commit,
        seed_taken_at: source.taken_at,
        inner_volume: volume,
        idmap_size: source.idmap_size,
    }))
}

fn missing_seed(slug: &str) -> Answer {
    unavailable(&format!(
        "Project [{slug}] has no running or sleeping default Instance with a seed snapshot to copy."
    ))
}
