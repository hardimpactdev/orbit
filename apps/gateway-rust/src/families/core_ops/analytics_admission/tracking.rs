//! Stored tracking Route identity and mutations for instance Analytics admission.
use std::collections::BTreeMap;

use laravel::db::AnyTransaction;
use serde::Serialize;

use crate::{engine, route_engine::invalid, route_publication};

#[derive(laravel::db::FromRow, Serialize)]
pub struct Identity {
    pub id: i64,
    pub domain: String,
    pub node_id: Option<i64>,
    pub cluster_id: Option<i64>,
    pub publication: String,
    router_assignment_id: Option<i64>,
    pub(super) router_node_id: Option<i64>,
    ingress_assignment_id: Option<i64>,
    pub(super) ingress_node_id: Option<i64>,
    pub(super) transition_node_id: Option<i64>,
    transition_cluster_id: Option<i64>,
    pub(super) transition_router_id: Option<i64>,
    transition_router_assignment_id: Option<i64>,
    transition_ingress_assignment_id: Option<i64>,
    pub(super) transition_ingress_id: Option<i64>,
    transition_dns_moved_at: Option<String>,
}

const IDENTITIES: &str = "
    with assignments as (
        select id, node_id, cluster_id, role,
               row_number() over (partition by cluster_id, role order by id) as rank
        from node_roles
        where cluster_id is not null and
             ((role='router' and status='active') or
              (role='ingress' and (status in ('active','provisioning') or
                  (status='failed' and failed_step like 'converge:%'))))
    )
    select r.id,r.domain,r.node_id,r.cluster_id,r.publication,r.transition_node_id,r.transition_cluster_id,
        strftime('%Y-%m-%dT%H:%M:%S',r.transition_dns_moved_at)||'+00:00' as transition_dns_moved_at,
        router.id as router_assignment_id,router.node_id as router_node_id,
        ingress.id as ingress_assignment_id,ingress.node_id as ingress_node_id,
        second_router.id as transition_router_assignment_id,second_router.node_id as transition_router_id,
        second_ingress.id as transition_ingress_assignment_id,second_ingress.node_id as transition_ingress_id
    from routes r
    left join assignments router on router.cluster_id=r.cluster_id and router.role='router' and router.rank=1
    left join assignments ingress on ingress.cluster_id=r.cluster_id and ingress.role='ingress' and ingress.rank=1
    left join assignments second_router on second_router.cluster_id=r.transition_cluster_id
        and second_router.role='router' and second_router.rank=1
    left join assignments second_ingress on second_ingress.cluster_id=r.transition_cluster_id
        and second_ingress.role='ingress' and second_ingress.rank=1";

pub async fn owner(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
) -> laravel::Result<Option<Identity>> {
    tx.query(laravel::db::sqlx::AssertSqlSafe(format!(
        "{IDENTITIES} where r.status in ('active','activating') and exists
          (select 1 from route_targets t where t.route_id=r.id and t.instance_id=?)
          order by (r.web_root is not null),r.id limit 1"
    )))
    .bind(instance)
    .select_one_as()
    .await
}

pub async fn snapshot(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
) -> laravel::Result<Vec<Identity>> {
    tx.query(laravel::db::sqlx::AssertSqlSafe(format!(
        "{IDENTITIES} where r.kind='analytics_tracking' and exists
          (select 1 from route_analytics_trackings t where t.route_id=r.id and t.instance_id=?)
          order by r.id"
    )))
    .bind(instance)
    .select_as()
    .await
}

pub struct Changes {
    pub publish: Vec<i64>,
    pub remove: Vec<i64>,
}

pub async fn reserve(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    owner: Option<&Identity>,
    existing: &[Identity],
    desired: &[String],
) -> laravel::Result<Changes> {
    let domains: BTreeMap<_, _> = existing
        .iter()
        .map(|route| (route.domain.as_str(), route))
        .collect();
    let at = engine::now();
    let mut changes = Changes {
        publish: Vec::new(),
        remove: Vec::new(),
    };
    for domain in desired {
        let owner = owner.ok_or_else(|| invalid("analytics.tracking_changed"))?;
        let route = match domains.get(domain.as_str()) {
            Some(current) => {
                if current.node_id != owner.node_id
                    || current.cluster_id != owner.cluster_id
                    || current.publication != owner.publication
                {
                    update_placement(tx, current, owner, &at).await?;
                    route_publication::stage_record(tx, current.id, false).await?;
                }
                current.id
            }
            None => {
                let present = tx
                    .query("select id from routes where domain=? limit 1")
                    .bind(domain)
                    .scalar::<i64>()
                    .await?;
                if present.is_some() {
                    return Err(laravel::abort_with(409, "analytics.host_taken"));
                }
                let id = tx.query("insert into routes (kind,domain,node_id,cluster_id,publication,provenance,status,sites_published,created_at,updated_at)
                    values ('analytics_tracking',?,?,?,?,'explicit','pending',0,?,?) returning id")
                    .bind(domain).bind(owner.node_id).bind(owner.cluster_id).bind(&owner.publication)
                    .bind(&at).bind(&at).insert_returning_id().await?
                    .ok_or_else(|| invalid("analytics.tracking_changed"))?;
                tx.query("insert into route_analytics_trackings (route_id,instance_id,created_at,updated_at) values (?,?,?,?)")
                    .bind(id).bind(instance).bind(&at).bind(&at).statement().await?;
                route_publication::stage_record(tx, id, true).await?;
                id
            }
        };
        changes.publish.push(route);
    }
    for current in existing
        .iter()
        .filter(|route| !changes.publish.contains(&route.id))
    {
        let changed = tx.query("update routes set status='retiring',sites_published=0,replacement_step=null,updated_at=?
                    where id=? and (status<>'retiring' or sites_published<>0 or replacement_step is not null)")
            .bind(&at).bind(current.id).statement().await?;
        if changed.rows_affected() != 0 {
            route_publication::stage_record(tx, current.id, false).await?;
        }
        changes.remove.push(current.id);
    }
    Ok(changes)
}

async fn update_placement(
    tx: &mut AnyTransaction<'_>,
    current: &Identity,
    owner: &Identity,
    at: &str,
) -> laravel::Result<()> {
    tx.query("update routes set
          transition_node_id=case when node_id is not ? or cluster_id is not ? then node_id else transition_node_id end,
          transition_cluster_id=case when node_id is not ? or cluster_id is not ? then cluster_id else transition_cluster_id end,
          transition_dns_moved_at=case when node_id is not ? or cluster_id is not ? then null else transition_dns_moved_at end,
          node_id=?,cluster_id=?,publication=?,updated_at=? where id=?")
        .bind(owner.node_id).bind(owner.cluster_id)
        .bind(owner.node_id).bind(owner.cluster_id)
        .bind(owner.node_id).bind(owner.cluster_id)
        .bind(owner.node_id).bind(owner.cluster_id).bind(&owner.publication)
        .bind(at).bind(current.id).statement().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn tracking_intent_keeps_ids_and_records_existing_placement() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        app.scope(async || {
            let db = crate::activity_http::gateway_db()?;
            for sql in [
                "create table routes (id integer primary key,domain text unique,kind text,publication text,node_id integer,cluster_id integer,
                    transition_node_id integer,transition_cluster_id integer,transition_dns_moved_at text,
                    status text,web_root text,sites_published integer,provenance text,replacement_step text,created_at text,updated_at text)",
                "create table node_roles (id integer,node_id integer,cluster_id integer,role text,status text,failed_step text)",
                "create table route_targets (route_id integer,instance_id integer)",
                "create table route_analytics_trackings (route_id integer primary key,instance_id integer,created_at text,updated_at text)",
                "insert into routes (id,domain,kind,publication,cluster_id,status,web_root,sites_published) values
                    (1,'docs.example.test','app','private',10,'active','docs',1),
                    (2,'app.example.test','app','public',10,'active',null,1),
                    (3,'moved.example.test','analytics_tracking','private',20,'active',null,1),
                    (4,'old.example.test','analytics_tracking','private',20,'active',null,1)",
                "insert into route_targets values (1,42),(2,42)",
                "insert into route_analytics_trackings (route_id,instance_id) values (3,42),(4,42)",
                "insert into node_roles values
                    (101,7,10,'router','active',null),(102,8,10,'ingress','failed','converge:reload'),
                    (103,9,20,'router','active',null),(104,10,20,'ingress','removing',null)",
            ] {
                db.query(sql).statement().await?;
            }

            let mut tx = db.begin().await?;
            let parent = owner(&mut tx, 42).await?.expect("authoritative Route");
            assert_eq!(parent.id, 2);
            let before = snapshot(&mut tx, 42).await?;
            let changes = reserve(
                &mut tx,
                42,
                Some(&parent),
                &before,
                &["moved.example.test".to_owned(), "new.example.test".to_owned()],
            )
            .await?;
            assert_eq!(changes.publish, [3, 5]);
            assert_eq!(changes.remove, [4]);

            let after = snapshot(&mut tx, 42).await?;
            let moved = serde_json::to_value(&after[0])?;
            assert_eq!(moved["cluster_id"], json!(10));
            assert_eq!(moved["publication"], "public");
            assert_eq!(moved["router_assignment_id"], json!(101));
            assert_eq!(moved["ingress_node_id"], json!(8));
            assert_eq!(moved["transition_cluster_id"], json!(20));
            assert_eq!(moved["transition_router_assignment_id"], json!(103));
            assert!(moved["transition_ingress_id"].is_null());
            assert_eq!(
                tx.query("select status from routes where id=4 and sites_published=0")
                    .scalar::<String>().await?.as_deref(),
                Some("retiring")
            );
            assert_eq!(
                tx.query("select status from routes where id=5 and sites_published=0")
                    .scalar::<String>().await?.as_deref(),
                Some("pending")
            );
            tx.rollback().await?;

            let mut tx = db.begin().await?;
            let before = snapshot(&mut tx, 42).await?;
            assert_eq!(before.iter().map(|route| route.id).collect::<Vec<_>>(), [3, 4]);
            let collision = reserve(&mut tx, 42, Some(&parent), &before, &["docs.example.test".to_owned()])
                .await.err().expect("unrelated Route hostname must remain reserved");
            assert!(collision.to_string().contains("analytics.host_taken"));
            Ok(())
        })
        .await
    }
}
