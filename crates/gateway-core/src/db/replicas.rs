//! An operator selects one destination at a time. The Operation id fences every publication,
//! including a retry of the same version and an enable following a disable.
use orbit_proto::replica::Verified;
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
    pub previous: Option<Verified>,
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
                verified_version, verified, previous, invalid FROM instance_replicas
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
            previous: decode(9)?,
            invalid: r.try_get(10)?,
        })
    })
    .collect()
}

pub async fn enable(i: &Instance, destination: &str, cluster: i64, operation: Uuid) -> Result<()> {
    sql("INSERT INTO instance_replicas
            (project_id,destination,source_id,source,cluster_id,enabled,intended_version,revision,operation_id)
         SELECT project_id, ?2, id, node, ?3, 1, seed_commit, seed_revision, ?4 FROM instances WHERE id=?1
         ON CONFLICT(project_id,destination) DO UPDATE SET
            source_id=excluded.source_id,source=excluded.source,cluster_id=excluded.cluster_id,
            enabled=1,invalid=0,intended_version=excluded.intended_version,revision=excluded.revision,operation_id=excluded.operation_id")?
        .bind(i.id).bind(destination).bind(cluster).bind(operation.to_string()).statement().await?;
    Ok(())
}

pub async fn disable(id: i64, destination: &str, operation: Uuid) -> Result<()> {
    sql("UPDATE instance_replicas SET enabled=0, operation_id=?3 WHERE source_id=?1 AND destination=?2")?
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
