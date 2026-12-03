//! Render before and prospective Caddy artifacts inside Analytics admission.
use futures_util::{StreamExt, TryStreamExt, stream};
use std::collections::{BTreeMap, BTreeSet};

use laravel::db::AnyTransaction;
use serde_json::{Value, json};

use crate::{
    credential_admission,
    route_engine::invalid,
    route_publication::{
        catalog::{Config, StoredCatalog},
        contributions::Contributions,
    },
};

/// Fetch the affected Nodes' extension descriptors before claiming the SQLite writer.
pub async fn contributions_from_worker(
    request_id: &str,
    caller: i64,
    nodes: impl IntoIterator<Item = i64>,
) -> laravel::Result<BTreeMap<i64, Contributions>> {
    let nodes: BTreeSet<_> = nodes.into_iter().collect();
    stream::iter(nodes)
        .map(|node| async move {
            Ok((
                node,
                credential_admission::caddy_contributions(request_id, caller, node).await?,
            ))
        })
        .buffer_unordered(8)
        .try_collect()
        .await
}

pub async fn capture(
    tx: &mut AnyTransaction<'_>,
    config: Config<'_>,
    contributions: &BTreeMap<i64, Contributions>,
) -> laravel::Result<BTreeMap<i64, Value>> {
    let mut files = BTreeMap::new();
    for (&node, descriptors) in contributions {
        let catalog =
            StoredCatalog::capture_with_contributions(tx, node, config, descriptors.clone())
                .await?;
        files.insert(node, catalog.render_stored()?);
    }
    Ok(files)
}

/// Capture the final publication using transient Route rows. Roll the projection
/// back before admission commits so the workflow keeps owning its checkpoints.
pub async fn prospective<T>(
    tx: &mut AnyTransaction<'_>,
    publish: &[i64],
    capture: impl AsyncFnOnce(&mut AnyTransaction<'_>) -> laravel::Result<T>,
) -> laravel::Result<T> {
    tx.query("savepoint orbit_analytics_caddy")
        .statement()
        .await?;
    let result = async {
        for &id in publish {
            tx.query(
                "update routes set status='active',sites_published=1,
                    transition_node_id=null,transition_cluster_id=null,transition_dns_moved_at=null,
                    replacement_step=case when publication='public' then 'public-activated' else null end
                 where kind='analytics_tracking' and id=?",
            )
            .bind(id)
            .statement()
            .await?;
        }
        capture(tx).await
    }.await;
    tx.query("rollback to orbit_analytics_caddy")
        .statement()
        .await?;
    tx.query("release orbit_analytics_caddy")
        .statement()
        .await?;
    result
}

pub fn changed_files(
    before: &BTreeMap<i64, Value>,
    after: &BTreeMap<i64, Value>,
) -> laravel::Result<Vec<Value>> {
    if !before.keys().eq(after.keys()) {
        return Err(invalid("caddy.input_invalid"));
    }
    let mut changed = Vec::new();
    for (&node, prior) in before {
        let next = &after[&node];
        let content = next["content"]
            .as_str()
            .ok_or_else(|| invalid("caddy.input_invalid"))?;
        if prior["content"] != next["content"] {
            changed.push(json!({"node_id": node, "content": content}));
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn projected_tracking_rows_do_not_escape_the_caddy_snapshot() -> laravel::Result<()> {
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
            let db = crate::activity_http::gateway_db()?;
            for sql in [
                "create table routes (id integer primary key, kind text, status text, sites_published integer,
                    transition_node_id integer, transition_cluster_id integer, transition_dns_moved_at text,
                    publication text, replacement_step text)",
                "insert into routes values (1,'analytics_tracking','pending',0,10,20,null,'public',null)",
            ] {
                db.query(sql).statement().await?;
            }
            let mut tx = db.begin().await?;
            let config = Config {
                gateway_checkout: "/srv/gateway", gateway_web: "/srv/web", gateway_home: file.path(),
                gateway_release_node: None, websocket_port: 8790, activation: None,
            };
            assert!(prospective(&mut tx, &[1], async |tx| capture(tx, config, &contributions_from_worker("test", 7, []).await?).await).await?.is_empty());
            let state = tx.query("select json_array(status,sites_published,transition_node_id,transition_cluster_id,replacement_step)
                from routes where id=1").scalar::<String>().await?.unwrap();
            assert_eq!(serde_json::from_str::<Value>(&state)?, json!(["pending",0,10,20,null]));
            Ok(())
        }).await
    }

    #[test]
    fn only_changed_whole_node_files_are_requested_for_publication() -> laravel::Result<()> {
        let before = BTreeMap::from([
            (1, json!({"content":"same"})),
            (2, json!({"content":"old"})),
        ]);
        let after = BTreeMap::from([
            (1, json!({"content":"same"})),
            (2, json!({"content":"new"})),
        ]);
        assert_eq!(
            changed_files(&before, &after)?,
            [json!({"node_id":2,"content":"new"})]
        );
        assert!(changed_files(&before, &BTreeMap::new()).is_err());
        Ok(())
    }
}
