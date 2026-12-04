//! Role assignments claimed in the same writer transaction as the public Operation.
use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::json;

use crate::activity_http::{Answer, error};

#[derive(laravel::db::FromRow)]
struct RoleRow {
    id: i64,
    status: String,
    failed_step: Option<String>,
    node_untouched: i64,
    fresh: i64,
}

#[derive(laravel::db::FromRow)]
struct Assigned {
    role: String,
}

#[derive(laravel::db::FromRow)]
struct Owner {
    node_id: i64,
    node: String,
    cluster: Option<String>,
}

#[derive(Debug)]
pub(super) struct RoleClaim {
    pub(super) assignment_id: i64,
    pub(super) created: bool,
}

const SINGLETON: &[&str] = &[
    "gateway",
    "vpn",
    "metrics",
    "websocket",
    "swamp",
    "analytics",
];
const CONFLICTS: &[(&str, &str)] = &[
    ("gateway", "app-dev"),
    ("gateway", "app-prod"),
    ("gateway", "database"),
    ("gateway", "analytics"),
    ("gateway", "ingress"),
    ("gateway", "ci-runner"),
    ("vpn", "database"),
    ("vpn", "ci-runner"),
    ("ingress", "app-dev"),
    ("ingress", "database"),
    ("app-dev", "app-prod"),
];

pub(super) async fn preflight(
    tx: &mut AnyTransaction<'_>,
    node: i64,
    cluster: Option<i64>,
    role: &str,
) -> laravel::Result<Option<Answer>> {
    if matches!(role, "vpn" | "router") {
        return Ok(Some(validation(
            role,
            &format!("Role [{role}] is protected from generic mutation."),
        )));
    }
    if role == "ingress" {
        let Some(cluster_id) = cluster else {
            return Ok(Some(validation(
                role,
                "Role [ingress] requires Cluster membership.",
            )));
        };
        let owner = tx
            .query(
                "select r.node_id, n.name as node, c.name as cluster from node_roles r
             join nodes n on n.id = r.node_id left join clusters c on c.id = r.cluster_id
             where r.role = 'ingress' and r.cluster_id = ? order by r.id limit 1",
            )
            .bind(cluster_id)
            .select_one_as::<Owner>()
            .await?;
        if let Some(owner) = owner.filter(|owner| owner.node_id != node) {
            return Ok(Some(validation(
                role,
                &format!(
                    "Role [ingress] is already assigned to Cluster [{}] node [{}].",
                    owner.cluster.as_deref().unwrap_or_default(),
                    owner.node,
                ),
            )));
        }
    }
    if SINGLETON.contains(&role) {
        let owner = tx
            .query(
                "select r.node_id, n.name as node, null as cluster from node_roles r
             join nodes n on n.id = r.node_id where r.role = ? order by r.id limit 1",
            )
            .bind(role)
            .select_one_as::<Owner>()
            .await?;
        if let Some(owner) = owner.filter(|owner| owner.node_id != node) {
            return Ok(Some(validation(
                role,
                &format!(
                    "Role [{role}] is already assigned to node [{}].",
                    owner.node,
                ),
            )));
        }
    }
    let existing = tx
        .query("select role from node_roles where node_id = ? and role != ? order by id")
        .bind(node)
        .bind(role)
        .select_as::<Assigned>()
        .await?;
    Ok(existing
        .into_iter()
        .find(|row| {
            let other = row.role.as_str();
            CONFLICTS.contains(&(role, other)) || CONFLICTS.contains(&(other, role))
        })
        .map(|row| {
            validation(
                role,
                &format!("Role [{role}] conflicts with assigned role [{}].", row.role),
            )
        }))
}

/// Claim a first add or a permitted convergence after scope checks and keyed replay.
/// The writer transaction also protects the plan and the final Operation binding.
pub(super) async fn claim_add(
    tx: &mut AnyTransaction<'_>,
    node: i64,
    cluster: Option<i64>,
    role: &str,
    converge: bool,
) -> laravel::Result<Result<RoleClaim, Answer>> {
    tx.query("update nodes set id = id where id = (select min(id) from nodes)")
        .statement()
        .await?;
    if let Some(answer) = preflight(tx, node, cluster, role).await? {
        return Ok(Err(answer));
    }
    let row = tx.query(
        "select id,status,failed_step,node_untouched,
          cast(coalesce(datetime(updated_at) > datetime('now','-660 seconds'),0) as integer) as fresh
         from node_roles where node_id = ? and role = ?",
    ).bind(node).bind(role).select_one_as::<RoleRow>().await?;
    let at = crate::firewall::now();
    if let Some(row) = row {
        if converge {
            if row.status != "active"
                && !(row.status == "provisioning" && row.fresh == 0)
                && !(row.status == "failed"
                    && row
                        .failed_step
                        .as_deref()
                        .is_some_and(|step| step.starts_with("converge:")))
            {
                return Ok(Err(validation(
                    role,
                    &format!(
                        "Role [{role}] cannot converge from status [{}].",
                        row.status
                    ),
                )));
            }
        } else if !(role == "ingress" && row.status == "active") {
            return Ok(Err(validation(
                role,
                &format!("Role [{role}] is already assigned; explicit convergence is required.",),
            )));
        }
        if row.status != "active" {
            tx.query(
                "update node_roles set status='provisioning', failed_step=null, error_code=null, node_untouched=?, updated_at=? where id=?",
            ).bind(row.status == "failed" && row.node_untouched == 1).bind(&at).bind(row.id).statement().await?;
        }
        return Ok(Ok(RoleClaim {
            assignment_id: row.id,
            created: false,
        }));
    }
    if converge {
        return Ok(Err(validation(
            role,
            &format!("Role [{role}] is not assigned; add it before convergence.",),
        )));
    }
    let assignment_id = tx.query(
        "insert into node_roles (node_id,cluster_id,role,status,node_untouched,created_at,updated_at)
         values (?,?,?,'provisioning',1,?,?) returning id",
    ).bind(node).bind(if role == "ingress" { cluster } else { None })
        .bind(role).bind(&at).bind(&at).insert_returning_id().await?
        .ok_or_else(|| crate::engine::fail("Node role claim vanished"))?;
    Ok(Ok(RoleClaim {
        assignment_id,
        created: true,
    }))
}

#[derive(Debug)]
pub(super) enum RemovalClaim {
    RecordOnly { assignment_id: i64 },
    Native { assignment_id: i64 },
}

/// Claim a removal once the caller has checked the role's publication and Cluster guards.
/// The stale Router path must hold the Cluster Router lock before entering this transaction.
pub(super) async fn claim_remove(
    tx: &mut AnyTransaction<'_>,
    node: i64,
    role: &str,
) -> laravel::Result<Result<RemovalClaim, Answer>> {
    let assignment = tx.query(
        "select id,status,failed_step,node_untouched,
          cast(coalesce(datetime(updated_at) > datetime('now','-660 seconds'),0) as integer) as fresh
         from node_roles where node_id = ? and role = ?",
    ).bind(node).bind(role).select_one_as::<RoleRow>().await?;
    let Some(assignment) = assignment else {
        return Ok(Err(error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        )));
    };
    if role != "router"
        && matches!(assignment.status.as_str(), "provisioning" | "removing")
        && assignment.fresh == 1
    {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "node_role.claim_busy",
            &format!(
                "Role [{role}] is {}; remove it once that work ends or its claim is stale.",
                assignment.status
            ),
            json!({"role":role,"reason":"claim_active","status":assignment.status}),
        )));
    }
    let assignment_id = assignment.id;
    if role == "agent" || (assignment.status == "failed" && assignment.node_untouched == 1) {
        return Ok(Ok(RemovalClaim::RecordOnly { assignment_id }));
    }
    tx.query(
        "update node_roles set status='removing', failed_step=null, error_code=null, node_untouched=0, updated_at=? where id=?",
    ).bind(crate::firewall::now()).bind(assignment_id).statement().await?;
    Ok(Ok(RemovalClaim::Native { assignment_id }))
}

fn validation(role: &str, message: &str) -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        message,
        json!({"field": "role", "role": role}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::{
        config::database::{ConnectionConfig, Database},
        db::DatabaseManager,
    };

    #[tokio::test]
    async fn keeps_active_assignments_serving_and_rejects_conflicting_roles() -> laravel::Result<()>
    {
        let db = DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))?;
        let mut tx = db.begin().await?;
        tx.query("create table nodes (id integer primary key, name text)")
            .statement()
            .await?;
        tx.query("create table node_roles (id integer primary key,node_id integer,cluster_id integer,role text,status text,failed_step text,error_code text,node_untouched integer,created_at text,updated_at text)").statement().await?;
        tx.query("insert into nodes values (1,'first'),(2,'second')")
            .statement()
            .await?;
        tx.query("insert into node_roles (id,node_id,role,status,node_untouched) values (1,1,'gateway','active',0)").statement().await?;
        let assignment = claim_add(&mut tx, 1, None, "gateway", true).await?.unwrap();
        assert_eq!(assignment.assignment_id, 1);
        assert!(!assignment.created);
        let status = tx
            .query("select status from node_roles where id = 1")
            .scalar::<String>()
            .await?;
        assert_eq!(status.as_deref(), Some("active"));
        assert!(
            claim_add(&mut tx, 2, None, "gateway", false)
                .await?
                .is_err()
        );
        assert!(
            claim_add(&mut tx, 1, None, "app-dev", false)
                .await?
                .is_err()
        );
        let added = claim_add(&mut tx, 2, None, "app-dev", false)
            .await?
            .unwrap();
        assert_eq!(added.assignment_id, 2);
        assert!(added.created);
        Ok(())
    }

    #[tokio::test]
    async fn only_fresh_claims_prevent_ordinary_role_removal() -> laravel::Result<()> {
        let db = DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))?;
        let mut tx = db.begin().await?;
        tx.query("create table node_roles (id integer primary key,node_id integer,role text,status text,failed_step text,error_code text,node_untouched integer,updated_at text)").statement().await?;
        tx.query("insert into node_roles values (1,1,'app-dev','provisioning',null,null,1,datetime('now'))").statement().await?;
        let refusal = claim_remove(&mut tx, 1, "app-dev").await?.unwrap_err();
        assert_eq!(refusal.1["error"]["code"], "node_role.claim_busy");
        tx.query("update node_roles set status='failed' where id=1")
            .statement()
            .await?;
        assert!(matches!(
            claim_remove(&mut tx, 1, "app-dev").await?.unwrap(),
            RemovalClaim::RecordOnly { assignment_id: 1 }
        ));
        tx.query("update node_roles set status='active' where id=1")
            .statement()
            .await?;
        assert!(matches!(
            claim_remove(&mut tx, 1, "app-dev").await?.unwrap(),
            RemovalClaim::Native { assignment_id: 1 }
        ));
        assert_eq!(
            tx.query("select status from node_roles where id=1")
                .scalar::<String>()
                .await?
                .as_deref(),
            Some("removing")
        );
        Ok(())
    }
}
