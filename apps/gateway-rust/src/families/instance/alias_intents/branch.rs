//! Recheck a Conn clone's branch under the same reservation as the create.
use std::collections::BTreeMap;

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::activity_http::{Answer, allows_serving, error};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct Selection {
    pub(crate) mode: String,
    pub(crate) target: String,
    pub(crate) base: Option<String>,
    pub(crate) source_sha: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct Repository {
    repository_url: Option<String>,
    source_access: String,
}

#[derive(laravel::db::FromRow)]
struct Holder {
    id: i64,
    name: String,
    node_id: i64,
}

#[derive(laravel::db::FromRow)]
struct Create {
    triggered_by: Option<String>,
    input: String,
}

/// Facts read from the remote before beginning the admission transaction.
pub(crate) struct ObservedHeads<'a> {
    pub(crate) repository_url: &'a str,
    pub(crate) source_access: &'a str,
    pub(crate) heads: &'a BTreeMap<String, String>,
}

#[allow(
    dead_code,
    reason = "The Conn public aliases will call this during admission"
)]
pub(crate) async fn reserve(
    tx: &mut AnyTransaction<'_>,
    project: i64,
    name: &str,
    caller: i64,
    mut selection: Selection,
    observed: &ObservedHeads<'_>,
) -> laravel::Result<Result<Selection, Answer>> {
    let Some(repository) = tx
        .query("select repository_url, source_access from projects where id=?")
        .bind(project)
        .select_one_as::<Repository>()
        .await?
    else {
        return Ok(Err(refusal(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!([]),
        )));
    };
    if repository.repository_url.as_deref() != Some(observed.repository_url)
        || repository.source_access != observed.source_access
    {
        return Ok(Err(refusal(
            StatusCode::BAD_GATEWAY,
            "source.head_unavailable",
            "The repository changed during admission.",
            json!([]),
        )));
    }

    let existing = tx
        .query("select id from instances where project_id=? and name=?")
        .bind(project)
        .bind(name)
        .scalar::<i64>()
        .await?;
    if let Some(instance) = existing {
        let create = tx
            .query(
                "select triggered_by,input from operations where kind='instance.create'
             and target_type='instance' and target_id=? order by id desc limit 1",
            )
            .bind(instance)
            .select_one_as::<Create>()
            .await?;
        let owner = format!("node:{caller}");
        let Some(create) = create.filter(|row| row.triggered_by.as_deref() == Some(&owner)) else {
            return Ok(Err(refusal(
                StatusCode::CONFLICT,
                "instance.name_taken",
                "Another caller holds this Instance name.",
                json!([]),
            )));
        };
        let input: Value = serde_json::from_str(&create.input)?;
        let stored = serde_json::from_value::<Selection>(input["branch_selection"].clone()).ok();
        let Some(stored) = stored.filter(|stored| {
            (&stored.mode, &stored.target, &stored.base)
                == (&selection.mode, &selection.target, &selection.base)
        }) else {
            return Ok(Err(refusal(
                StatusCode::CONFLICT,
                "instance.placement_conflict",
                "Instance placement is immutable.",
                json!([]),
            )));
        };
        selection = stored;
    }

    let holder = tx.query(
        "select i.id, i.name, i.node_id from instances i join projects p on p.id=i.project_id
         where i.project_id=? and i.id is not ?
         and coalesce(i.branch, i.branch_override, case when i.name='default' then p.default_branch else i.name end)=?
         order by i.id limit 1",
    ).bind(project).bind(existing).bind(&selection.target).select_one_as::<Holder>().await?;
    if let Some(holder) = holder {
        let details = if allows_serving(caller, holder.node_id).await? {
            json!({"instance":{"id":holder.id,"name":holder.name}})
        } else {
            json!({})
        };
        return Ok(Err(refusal(
            StatusCode::CONFLICT,
            "branch.in_use",
            "Branch is held by an Instance.",
            details,
        )));
    }
    if existing.is_none() {
        return Ok(observe(selection, observed.heads));
    }
    Ok(Ok(selection))
}

fn observe(
    mut selection: Selection,
    heads: &BTreeMap<String, String>,
) -> Result<Selection, Answer> {
    let source = selection.base.as_deref().unwrap_or(&selection.target);
    let Some(head) = heads.get(source) else {
        return Err(refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            "branch.not_found",
            "Remote branch does not exist.",
            json!({"field":if selection.mode == "new" { "branch.from" } else { "branch.name" }}),
        ));
    };
    if selection.mode == "new" && heads.contains_key(&selection.target) {
        return Err(refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            "branch.exists",
            "A branch with this name already exists.",
            json!({"field":"name","branch":selection.target}),
        ));
    }
    selection.source_sha = Some(head.clone());
    Ok(selection)
}

fn refusal(status: StatusCode, code: &'static str, detail: &'static str, details: Value) -> Answer {
    error(status, code, detail, details)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_branch_freezes_the_base_head_and_refuses_an_existing_target() {
        let intent = Selection {
            mode: "new".into(),
            target: "topic".into(),
            base: Some("main".into()),
            source_sha: None,
        };
        let mut heads = BTreeMap::from([("main".into(), "b".repeat(40))]);
        let observed = observe(intent.clone(), &heads).unwrap();
        assert_eq!(
            observed.source_sha.as_deref(),
            heads.get("main").map(String::as_str)
        );
        heads.insert("topic".into(), "c".repeat(40));
        let answer = observe(intent, &heads).unwrap_err();
        assert_eq!(answer.2, Some("branch.exists"));
    }
    #[tokio::test]
    async fn retry_uses_the_admitted_head_for_its_owner_only() -> laravel::Result<()> {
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
            for sql in [
                "create table projects(id integer, repository_url text, source_access text, default_branch text)",
                "create table instances(id integer, project_id integer, node_id integer, name text, branch text, branch_override text)",
                "create table operations(id integer,kind text,target_type text,target_id integer,triggered_by text,input text)",
                "insert into projects values (1,'https://github.com/orbit/example','github_app','main')",
                "insert into instances values (9,1,2,'work',null,'topic')",
            ] {
                db.query(sql).statement().await?;
            }
            let mut intent = Selection {
                mode: "new".into(), target: "topic".into(), base: Some("main".into()),
                source_sha: Some("a".repeat(40)),
            };
            db.query("insert into operations values (10,'instance.create','instance',9,'node:2',?)")
                .bind(json!({"branch_selection":intent}).to_string()).statement().await?;
            let heads = BTreeMap::from([("main".into(), "b".repeat(40))]);
            let observed = ObservedHeads {
                repository_url: "https://github.com/orbit/example",
                source_access: "github_app",
                heads: &heads,
            };
            let mut tx = db.begin().await?;
            intent.source_sha = None;
            let same = reserve(&mut tx, 1, "work", 2, intent.clone(), &observed)
                .await?.unwrap();
            assert_eq!(same.source_sha, Some("a".repeat(40)));
            let other = reserve(&mut tx, 1, "work", 3, intent, &observed)
                .await?.unwrap_err();
            assert_eq!(other.2, Some("instance.name_taken"));
            tx.rollback().await?;
            Ok(())
        }).await
    }
}
