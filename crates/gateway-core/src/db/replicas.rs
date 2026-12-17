//! An operator selects one destination at a time. The Operation id fences every publication,
//! including a retry of the same version and an enable following a disable.
use orbit_proto::replica::{Identity, Plan, Verified};
use uuid::Uuid;

use super::{Result, instances::Instance, sql};

#[derive(Debug)]
pub struct Replica {
    pub destination: String,
    pub source: String,
    pub cluster_id: i64,
    pub enabled: bool,
    pub intended_version: String,
    pub revision: i64,
    pub operation: Uuid,
    pub verified_version: Option<String>,
    pub verified: Option<Verified>,
    pub invalid: bool,
}

pub async fn revision(id: i64) -> Result<i64> {
    sql("SELECT seed_revision FROM instances WHERE id = ?1")?
        .bind(id)
        .scalar()
        .await?
        .ok_or_else(|| laravel::Error::msg("missing seed source"))
}

pub async fn list(id: i64, destination: Option<&str>) -> Result<Vec<Replica>> {
    sql(
        "SELECT destination, source, cluster_id, enabled, intended_version, revision, operation_id,
                verified_version, verified, invalid FROM instance_replicas
         WHERE source_id = ?1 AND (?2 IS NULL OR destination = ?2) ORDER BY destination",
    )?
    .bind(id)
    .bind(destination)
    .select()
    .await?
    .iter()
    .map(|r| {
        let decode = |index| -> Result<Option<Verified>> {
            r.try_get::<Option<String>>(index)?
                .map(|s| {
                    serde_json::from_str(&s)
                        .map_err(|_| laravel::Error::msg("invalid replica identity"))
                })
                .transpose()
        };
        Ok(Replica {
            destination: r.try_get(0)?,
            source: r.try_get(1)?,
            cluster_id: r.try_get(2)?,
            enabled: r.try_get(3)?,
            intended_version: r.try_get(4)?,
            revision: r.try_get(5)?,
            operation: r
                .try_get::<String>(6)?
                .parse()
                .map_err(|_| laravel::Error::msg("invalid replica Operation"))?,
            verified_version: r.try_get(7)?,
            verified: decode(8)?,
            invalid: r.try_get(9)?,
        })
    })
    .collect()
}

/// The source Instance and destination of every enabled replica, or of those with `node` as source or destination.
pub async fn enabled(node: Option<&str>) -> Result<Vec<(i64, String)>> {
    sql("SELECT source_id, destination FROM instance_replicas
         WHERE enabled = 1 AND (?1 IS NULL OR source = ?1 OR destination = ?1)
         ORDER BY source_id, destination")?
    .bind(node)
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
    .collect()
}

pub async fn enable(i: &Instance, destination: &str, cluster: i64, operation: Uuid) -> Result<()> {
    sql("INSERT INTO instance_replicas
            (project_id,destination,source_id,source,cluster_id,enabled,intended_version,revision,operation_id)
         SELECT project_id, ?2, id, node, ?3, 1, seed_commit, seed_revision, ?4 FROM instances WHERE id=?1
         ON CONFLICT(project_id,destination) DO UPDATE SET
            verified=CASE WHEN source_id=excluded.source_id AND source=excluded.source AND cluster_id=excluded.cluster_id THEN verified END,
            previous=CASE WHEN source_id=excluded.source_id AND source=excluded.source AND cluster_id=excluded.cluster_id THEN previous END,
            verified_version=CASE WHEN source_id=excluded.source_id AND source=excluded.source AND cluster_id=excluded.cluster_id THEN verified_version END,
            source_id=excluded.source_id,source=excluded.source,cluster_id=excluded.cluster_id,
            enabled=1,invalid=0,intended_version=excluded.intended_version,revision=excluded.revision,operation_id=excluded.operation_id")?
        .bind(i.id).bind(destination).bind(cluster).bind(operation.to_string()).statement().await?;
    Ok(())
}

/// A disable replaces the selected id, but its fenced transfer may still be running.
pub async fn open_transfer(id: i64, destination: &str) -> Result<Option<super::Operation>> {
    sql("SELECT rowid, id, node, kind, params, status, result, error, created_at, finished_at, error_code
         FROM operations WHERE status IN ('queued','running') AND kind=?1 AND node=?2
         AND json_extract(params,'$.source_instance_id')=?3 AND json_extract(params,'$.enabled')=1
         LIMIT 1")?
        .bind(orbit_proto::action::INSTANCE_REPLICA)
        .bind(destination)
        .bind(id)
        .select_one()
        .await?
        .as_ref()
        .map(|r| super::operation_row(r).map(|(_, op)| op))
        .transpose()
}

/// Restore intent without lifting the disable's publication fence or advancing the revision.
pub async fn reenable(id: i64, destination: &str) -> Result<()> {
    sql("UPDATE instance_replicas SET enabled=1 WHERE source_id=?1 AND destination=?2")?
        .bind(id)
        .bind(destination)
        .update()
        .await?;
    Ok(())
}

pub async fn disable(id: i64, destination: &str, operation: Uuid) -> Result<()> {
    sql("UPDATE instance_replicas SET enabled=0, verified=NULL, previous=NULL, operation_id=?3 WHERE source_id=?1 AND destination=?2")?
        .bind(id).bind(destination).bind(operation.to_string()).update().await?;
    Ok(())
}

/// Only the still-selected Operation can replace the verified pointer. No old snapshot is overwritten.
pub async fn publish(id: i64, destination: &str, verified: &Verified) -> Result<bool> {
    let count=sql("UPDATE instance_replicas SET previous=verified, verified=?4, verified_version=intended_version
         WHERE source_id=?1 AND destination=?2 AND operation_id=?3 AND enabled=1
           AND EXISTS (SELECT 1 FROM operations o WHERE o.id=?3 AND o.status='running')
           AND EXISTS (SELECT 1 FROM instances i WHERE i.id=?1 AND i.name='default' AND i.status='active'
             AND i.node=instance_replicas.source AND i.seed_revision=instance_replicas.revision
             AND i.seed_commit=instance_replicas.intended_version AND i.seed_snapshot='seed-'||i.seed_commit)
           AND (SELECT count(*) FROM cluster_nodes m WHERE m.cluster_id=instance_replicas.cluster_id
                  AND m.node IN (instance_replicas.source,instance_replicas.destination))=2")?
        .bind(id).bind(destination).bind(verified.generation.to_string())
        .bind(serde_json::to_string(verified).map_err(|_|laravel::Error::msg("invalid replica"))?).update().await?;
    Ok(count == 1)
}

/// A failed recheck on a copy invalidates only the generation actually used by that order.
pub async fn invalidate(destination: &str, generation: &str) -> Result<()> {
    sql("UPDATE instance_replicas SET invalid=1 WHERE destination=?1 AND operation_id=?2 AND enabled=1")?
        .bind(destination).bind(generation).update().await?;
    Ok(())
}

/// Register both ends in a single statement before the first allocation. No tickets or
/// credentials are in the plan. A Gateway restart cannot orphan a superseded generation.
pub async fn track(plan: &Plan) -> Result<()> {
    sql(
        "INSERT INTO instance_replica_resources (generation,staging,plan)
         VALUES (?1,1,?2),(?1,0,?2)",
    )?
    .bind(plan.generation.to_string())
    .bind(serde_json::to_string(plan).map_err(|_| laravel::Error::msg("invalid replica plan"))?)
    .statement()
    .await?;
    Ok(())
}

pub async fn remember(verified: &Verified) -> Result<()> {
    let count = sql("UPDATE instance_replica_resources SET identity=?2
                     WHERE generation=?1 AND staging=0 AND identity IS NULL")?
    .bind(verified.generation.to_string())
    .bind(
        serde_json::to_string(&verified.identity)
            .map_err(|_| laravel::Error::msg("invalid replica verification"))?,
    )
    .update()
    .await?;
    if count != 1 {
        return Err(laravel::Error::msg("missing replica generation"));
    }
    Ok(())
}

pub struct Resource {
    pub plan: Plan,
    pub staging: bool,
    pub identity: Option<Identity>,
}

/// Published generations can move only from current to previous to retired. Neither an
/// enable nor a retry can reselect a retired id. Source deletion removes both references.
pub async fn pending() -> Result<Vec<Resource>> {
    sql("SELECT g.generation,g.plan,g.staging,g.identity FROM instance_replica_resources g
         WHERE NOT EXISTS (SELECT 1 FROM operations o WHERE o.id=g.generation AND o.status IN ('queued','running'))
         AND (g.staging=1 OR NOT EXISTS (
             SELECT 1 FROM instance_replicas r WHERE r.enabled=1 AND
             (json_extract(r.verified,'$.generation')=g.generation
             OR json_extract(r.previous,'$.generation')=g.generation)))
         ORDER BY g.staging DESC,g.generation")?.select().await?.iter().map(|r| {
            let bad = || laravel::Error::msg("invalid replica cleanup record");
            let plan: Plan = serde_json::from_str(&r.try_get::<String>(1)?).map_err(|_|bad())?;
            if plan.generation.to_string() != r.try_get::<String>(0)? { return Err(bad()); }
            Ok(Resource {
                plan,
                staging: r.try_get(2)?,
                identity: r.try_get::<Option<String>>(3)?.map(|s| serde_json::from_str(&s).map_err(|_|bad())).transpose()?,
            })
        }).collect()
}

pub async fn cleaned(generation: Uuid, staging: bool) -> Result<()> {
    sql("DELETE FROM instance_replica_resources WHERE generation=?1 AND staging=?2")?
        .bind(generation.to_string())
        .bind(staging)
        .delete()
        .await?;
    Ok(())
}
