//! Shared authorization and fences for the public Router mutations.
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    net::SocketAddr,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    time::Duration,
};

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::json;

use crate::activity_http::{
    Answer, NodeRow, active_peer, allows_serving, error, gateway_access, gateway_db, target_access,
};

#[derive(Clone, Copy)]
pub(super) enum Mutation {
    Set { cluster: i64, node: i64 },
    Unset { cluster: i64 },
}

impl Mutation {
    pub(super) fn cluster(self) -> i64 {
        match self {
            Self::Set { cluster, .. } | Self::Unset { cluster } => cluster,
        }
    }

    pub(super) fn fingerprint(self, body: &[u8]) -> String {
        let cluster = self.cluster();
        let target = match self {
            Self::Set { node, .. } => format!(r#"{{"cluster":{cluster},"node":{node}}}"#),
            Self::Unset { .. } => format!(r#"{{"cluster":{cluster}}}"#),
        };
        crate::public_http::operation_fingerprint(None, &target, body)
    }

    /// The public unset Request requires the JSON boolean true. The set
    /// controller consumes only its bound path parameters.
    pub(super) fn validate(self, input: &serde_json::Value) -> Result<(), Answer> {
        if matches!(self, Self::Set { .. }) || input["force"] == true {
            return Ok(());
        }
        let force = &input["force"];
        let required = force.is_null()
            || force.as_str().is_some_and(str::is_empty)
            || force.as_array().is_some_and(Vec::is_empty)
            || force.as_object().is_some_and(serde_json::Map::is_empty);
        let message = if required {
            "The force field is required."
        } else {
            "The force field must be true."
        };
        Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            json!({"force":[message]}),
        ))
    }

    /// Resolve the same declared serving scope as the ordinary PHP routes.
    pub(super) async fn authorize(self, peer: SocketAddr) -> laravel::Result<Option<Answer>> {
        let caller = match active_peer(peer).await? {
            Ok(caller) => caller,
            Err(answer) => return Ok(Some(answer)),
        };
        let db = gateway_db()?;
        if db
            .query("select id from clusters where id = ?")
            .bind(self.cluster())
            .scalar::<i64>()
            .await?
            .is_none()
        {
            return Ok(Some(not_found()));
        }

        if let Self::Set { node, .. } = self {
            let target = db
                .query("select id, name from nodes where id = ?")
                .bind(node)
                .select_one_as::<NodeRow>()
                .await?;
            return match target {
                Some(node) => target_access(&caller, node.id, &node.name).await,
                None => Ok(Some(not_found())),
            };
        }

        let members = db
            .query("select id, name from nodes where cluster_id = ? order by id")
            .bind(self.cluster())
            .select_as::<NodeRow>()
            .await?;
        let Some(first) = members.first() else {
            return gateway_access(&caller).await;
        };
        for node in &members {
            if allows_serving(caller.id, node.id).await? {
                return Ok(None);
            }
        }
        target_access(&caller, first.id, &first.name).await
    }

    pub(super) async fn transition_conflict(
        self,
        tx: &mut AnyTransaction<'_>,
    ) -> laravel::Result<Option<Answer>> {
        let cluster = self.cluster();
        let stale_removal = tx
            .query(
                "select o.id from operations o join node_roles r on r.node_id = o.target_id
                 where o.kind = 'node.role_remove' and o.target_type = 'node'
                   and o.status in ('queued','running','waiting') and r.role = 'router'
                   and r.status = 'removing' and r.cluster_id = ? limit 1",
            )
            .bind(cluster)
            .scalar::<i64>()
            .await?
            .is_some();
        if stale_removal {
            return Ok(Some(conflict(
                "A stale router assignment of the Cluster is being removed. Retry when its node:role:remove ends.",
            )));
        }
        let held = tx
            .query("select id from operations where lock_key = ? limit 1")
            .bind(format!("cluster_router:{cluster}"))
            .scalar::<i64>()
            .await?
            .is_some();
        let replacing = if let Self::Set { node, .. } = self {
            tx.query(
                "select id from node_roles where role = 'router' and cluster_id = ? and node_id != ?
                    and status in ('provisioning','failed','active')
                    and (case when substr(failed_step,1,9) = 'rollback:' then substr(failed_step,10) else failed_step end)
                        in ('router-certificate','firewall-policy','workload-verify','router-caddy',
                            'dns-publication','database','cleanup')
                    limit 1",
            )
            .bind(cluster)
            .bind(node)
            .scalar::<i64>()
            .await?
            .is_some()
        } else {
            false
        };
        Ok((held || replacing)
            .then(|| conflict("Another Cluster Router replacement is in progress.")))
    }
}

#[derive(laravel::db::FromRow)]
struct Assignment {
    id: i64,
    node_id: i64,
    status: String,
}

#[derive(laravel::db::FromRow)]
struct Cluster {
    name: String,
    state: String,
    tld: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct Id {
    id: i64,
}

#[derive(serde::Serialize)]
pub(super) struct SetTopology {
    pub(super) cluster_id: i64,
    pub(super) node_id: i64,
    pub(super) candidate_role_id: i64,
    pub(super) old_role_id: Option<i64>,
    pub(super) old_node_id: Option<i64>,
    pub(super) route_ids: Vec<i64>,
    pub(super) node_ids: Vec<i64>,
}

#[derive(serde::Serialize)]
pub(super) struct UnsetTopology {
    pub(super) cluster_id: i64,
    #[serde(skip)]
    pub(super) root_node_id: i64,
    pub(super) assignment_ids: Vec<i64>,
    pub(super) node_ids: Vec<i64>,
}

/// Claim the candidate after replay and replacement checks in the caller's writer
/// transaction. The caller rolls this claim back if the catalog or workflow input cannot be built.
pub(super) async fn claim_set(
    tx: &mut AnyTransaction<'_>,
    cluster: i64,
    node: i64,
) -> laravel::Result<Result<SetTopology, Answer>> {
    if tx
        .query("select id from clusters where id = ?")
        .bind(cluster)
        .scalar::<i64>()
        .await?
        .is_none()
    {
        return Ok(Err(not_found()));
    }
    let member = tx
        .query("select id from nodes where id = ? and cluster_id = ? and status = 'active'")
        .bind(node)
        .bind(cluster)
        .scalar::<i64>()
        .await?;
    if member.is_none() {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "cluster.router_node_invalid",
            "A Cluster Router must be an active member Node.",
            json!({}),
        )));
    }
    let mutation = Mutation::Set { cluster, node };
    if let Some(answer) = mutation.transition_conflict(tx).await? {
        return Ok(Err(answer));
    }
    let assignments = assignments(tx, cluster).await?;
    let old = assignments.iter().find(|row| row.status == "active");
    let existing = assignments.iter().find(|row| row.node_id == node);
    let at = crate::firewall::now();
    let candidate_role_id = if let Some(candidate) = existing {
        if candidate.status != "active" {
            tx.query(
                "update node_roles set status = 'provisioning', error_code = null,
                  failed_step = case when status = 'failed' then null else failed_step end,
                  updated_at = ? where id = ?",
            )
            .bind(&at)
            .bind(candidate.id)
            .statement()
            .await?;
        }
        candidate.id
    } else {
        tx.query(
            "insert into node_roles (node_id,cluster_id,role,status,node_untouched,created_at,updated_at)
             values (?,?,'router','provisioning',0,?,?) returning id",
        ).bind(node).bind(cluster).bind(&at).bind(&at).insert_returning_id().await?
            .ok_or_else(|| crate::engine::fail("Router assignment admission vanished"))?
    };
    let route_ids = tx
        .query("select id from routes where cluster_id = ? order by id")
        .bind(cluster)
        .select_as::<Id>()
        .await?
        .into_iter()
        .map(|row| row.id)
        .collect();
    let workload_nodes = tx
        .query(
            "select n.id from nodes n where exists (
            select 1 from instances i join route_targets t on t.instance_id = i.id
            join routes r on r.id = t.route_id where i.node_id = n.id and r.cluster_id = ?
         ) order by n.id",
        )
        .bind(cluster)
        .select_as::<Id>()
        .await?;
    let node_ids = unique_ids(
        std::iter::once(node)
            .chain(assignments.iter().map(|role| role.node_id))
            .chain(workload_nodes.into_iter().map(|row| row.id))
            .chain(dns_participants(tx).await?),
    );
    Ok(Ok(SetTopology {
        cluster_id: cluster,
        node_id: node,
        candidate_role_id,
        old_role_id: old.map(|role| role.id),
        old_node_id: old.map(|role| role.node_id),
        route_ids,
        node_ids,
    }))
}

pub(super) async fn capture_unset(
    tx: &mut AnyTransaction<'_>,
    cluster_id: i64,
) -> laravel::Result<Result<UnsetTopology, Answer>> {
    let Some(cluster) = tx
        .query("select name,state,tld from clusters where id = ?")
        .bind(cluster_id)
        .select_one_as::<Cluster>()
        .await?
    else {
        return Ok(Err(not_found()));
    };
    if let Some(answer) = (Mutation::Unset {
        cluster: cluster_id,
    })
    .transition_conflict(tx)
    .await?
    {
        return Ok(Err(answer));
    }
    #[derive(laravel::db::FromRow)]
    struct Status {
        status: String,
    }
    let statuses = tx
        .query("select distinct status from routes where cluster_id = ?")
        .bind(cluster_id)
        .select_as::<Status>()
        .await?;
    if statuses.iter().any(|row| row.status == "active") {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "route.reconciliation_required",
            "The active Route cannot change until coordinated reconciliation is available.",
            json!({}),
        )));
    }
    if !statuses.is_empty() {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "cluster.routes_require_router",
            &format!(
                "Cluster [{}] still owns Routes that require its Router.",
                cluster.name
            ),
            json!({}),
        )));
    }
    if cluster.state == "active" && cluster.tld.is_some() {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "cluster.active_router_required",
            "Deactivate the TLD-bearing Cluster or remove its TLD before clearing its Router.",
            json!({}),
        )));
    }
    let assignments = assignments(tx, cluster_id).await?;
    let node_ids = unique_ids(
        assignments
            .iter()
            .map(|role| role.node_id)
            .chain(dns_participants(tx).await?),
    );
    let root_node_id = if let Some(id) = node_ids.first().copied() {
        Some(id)
    } else {
        tx.query("select id from nodes where cluster_id = ? order by id limit 1")
            .bind(cluster_id)
            .scalar::<i64>()
            .await?
    };
    match root_node_id {
        Some(root_node_id) => Ok(Ok(UnsetTopology {
            cluster_id,
            root_node_id,
            assignment_ids: assignments.into_iter().map(|role| role.id).collect(),
            node_ids,
        })),
        None => Ok(Err(error(
            StatusCode::CONFLICT,
            "cluster.node_required",
            "The Cluster requires a stored Node for this Operation.",
            json!({}),
        ))),
    }
}

async fn assignments(
    tx: &mut AnyTransaction<'_>,
    cluster: i64,
) -> laravel::Result<Vec<Assignment>> {
    tx.query("select id,node_id,status from node_roles where role = 'router' and cluster_id = ? order by id")
        .bind(cluster).select_as::<Assignment>().await
}

async fn dns_participants(tx: &mut AnyTransaction<'_>) -> laravel::Result<Vec<i64>> {
    let rows = tx
        .query(
            "select n.id from nodes n where exists (
          select 1 from node_roles r where r.node_id = n.id and r.role in ('vpn','gateway')
         ) order by n.id",
        )
        .select_as::<Id>()
        .await?;
    Ok(rows.into_iter().map(|row| row.id).collect())
}

fn unique_ids(ids: impl IntoIterator<Item = i64>) -> Vec<i64> {
    let mut seen = std::collections::BTreeSet::new();
    ids.into_iter().filter(|id| seen.insert(*id)).collect()
}

/// Keep this handle alive until the admission transaction commits or rolls back. The
/// lock is also taken by PHP role removal and the release running the previous front door.
pub(in crate::families) async fn lock_router(
    orbit_home: &Path,
    cluster: i64,
    wait: Duration,
) -> laravel::Result<Result<File, Answer>> {
    let dir = orbit_home.join("locks/cluster-router");
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join(format!("cluster-{cluster}.lock")))?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;

    let deadline = tokio::time::Instant::now() + wait.min(Duration::from_secs(30));
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Ok(file)),
            Err(TryLockError::Error(error)) => return Err(error.into()),
            Err(TryLockError::WouldBlock) => {}
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Ok(Err(error(
                StatusCode::CONFLICT,
                "cluster.router_busy",
                "Another Cluster Router operation is active. Retry the request.",
                json!({}),
            )));
        }
        tokio::time::sleep(remaining.min(Duration::from_millis(10))).await;
    }
}

fn conflict(message: &str) -> Answer {
    error(
        StatusCode::CONFLICT,
        "cluster.router_transition_conflict",
        message,
        json!({}),
    )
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
    use laravel::{
        config::database::{ConnectionConfig, Database},
        db::DatabaseManager,
    };

    #[test]
    fn router_unset_requires_explicit_boolean_consent() {
        let unset = Mutation::Unset { cluster: 7 };
        assert!(unset.validate(&json!({"force":true})).is_ok());
        let missing = unset.validate(&json!({})).unwrap_err();
        assert_eq!(
            missing.1["error"]["details"]["force"][0],
            "The force field is required."
        );
        for supplied in [json!(false), json!("true"), json!(1)] {
            let denied = unset.validate(&json!({"force":supplied})).unwrap_err();
            assert_eq!(
                denied.1["error"]["details"]["force"][0],
                "The force field must be true."
            );
        }
        let set = Mutation::Set {
            cluster: 7,
            node: 5,
        };
        assert!(set.validate(&json!({})).is_ok());
        assert_ne!(set.fingerprint(b"{}"), unset.fingerprint(b"{}"));
        assert_ne!(
            set.fingerprint(b"{}"),
            (Mutation::Set {
                cluster: 7,
                node: 6
            })
            .fingerprint(b"{}")
        );
    }

    #[tokio::test]
    async fn router_fence_uses_the_php_lock_path_and_keeps_other_clusters_free()
    -> laravel::Result<()> {
        let home = tempfile::tempdir()?;
        let first = lock_router(home.path(), 42, Duration::ZERO).await?.unwrap();
        let path = home.path().join("locks/cluster-router/cluster-42.lock");
        assert!(path.is_file());
        assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
        let busy = lock_router(home.path(), 42, Duration::ZERO)
            .await?
            .unwrap_err();
        assert_eq!(busy.1["error"]["code"], "cluster.router_busy");
        assert!(lock_router(home.path(), 43, Duration::ZERO).await?.is_ok());
        drop(first);
        assert!(lock_router(home.path(), 42, Duration::ZERO).await?.is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn an_interrupted_replacement_only_fences_the_competing_router() -> laravel::Result<()> {
        let db = DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))?;
        let mut tx = db.begin().await?;
        tx.query("create table node_roles (id integer primary key, role text, cluster_id integer, node_id integer, status text, failed_step text)").statement().await?;
        tx.query("create table operations (id integer primary key, kind text, target_type text, target_id integer, status text, lock_key text)").statement().await?;
        tx.query("insert into node_roles values (1,'router',7,2,'failed','rollback:router-caddy')")
            .statement()
            .await?;

        let retry = Mutation::Set {
            cluster: 7,
            node: 2,
        };
        assert!(retry.transition_conflict(&mut tx).await?.is_none());
        let overlap = Mutation::Set {
            cluster: 7,
            node: 3,
        };
        assert!(overlap.transition_conflict(&mut tx).await?.is_some());
        tx.query("update node_roles set status = 'removing'")
            .statement()
            .await?;
        tx.query("insert into operations values (1,'node.role_remove','node',2,'running',null)")
            .statement()
            .await?;
        let unset = Mutation::Unset { cluster: 7 };
        let answer = unset.transition_conflict(&mut tx).await?.unwrap();
        assert_eq!(
            answer.1["error"]["code"],
            "cluster.router_transition_conflict"
        );
        tx.query("update operations set status = 'succeeded'")
            .statement()
            .await?;
        assert!(unset.transition_conflict(&mut tx).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn stored_router_topology_keeps_candidate_workload_and_dns_participants()
    -> laravel::Result<()> {
        let db = DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))?;
        let mut tx = db.begin().await?;
        for statement in [
            "create table nodes (id integer primary key, cluster_id integer, status text)",
            "create table node_roles (id integer primary key, role text, cluster_id integer, node_id integer, status text, failed_step text, error_code text, node_untouched integer, created_at text, updated_at text)",
            "create table operations (id integer primary key, kind text, target_type text, target_id integer, status text, lock_key text)",
            "create table routes (id integer primary key, cluster_id integer, status text)",
            "create table route_targets (route_id integer, instance_id integer)",
            "create table instances (id integer primary key, node_id integer)",
            "create table clusters (id integer primary key, name text, state text, tld text)",
            "insert into clusters values (7,'demo','inactive',null)",
            "insert into nodes values (1,null,'active'),(2,7,'active'),(3,7,'active'),(4,7,'active')",
            "insert into node_roles (id,role,cluster_id,node_id,status) values (1,'gateway',null,1,'active'),(2,'router',7,2,'active')",
            "insert into routes values (5,7,'active')",
            "insert into route_targets values (5,1)",
            "insert into instances values (1,4)",
        ] {
            tx.query(statement).statement().await?;
        }
        let denied = capture_unset(&mut tx, 7).await?.err().unwrap();
        assert_eq!(denied.1["error"]["code"], "route.reconciliation_required");
        let topology = claim_set(&mut tx, 7, 3).await?.unwrap();
        assert_eq!(topology.old_role_id, Some(2));
        assert_eq!(topology.route_ids, [5]);
        assert_eq!(topology.node_ids, [3, 2, 4, 1]);
        assert_eq!(topology.candidate_role_id, 3);

        tx.query("delete from routes").statement().await?;
        let clear = capture_unset(&mut tx, 7).await?.unwrap();
        assert_eq!(clear.root_node_id, 2);
        assert_eq!(clear.assignment_ids, [2, 3]);
        assert_eq!(clear.node_ids, [2, 3, 1]);
        Ok(())
    }
}
