//! An operator selects one destination at a time. The Operation id fences every publication,
//! including a retry of the same version and an enable following a disable.
use orbit_proto::replica::{Identity, Part, Plan, Verified};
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

// Generation keys are UUIDs. A persistent stage instead has one namespaced key
// per pair, with the same source/destination discriminator as a generation.
// Keep the latest plan so a stale receipt cannot retire a re-enabled pair.
fn stage_key(p: &Plan, part: Part) -> String {
    format!(
        "{}-stage:{}",
        match part {
            Part::Container => "root",
            Part::Inner => "inner",
        },
        serde_json::json!([p.instance_id, p.source, p.destination])
    )
}

pub async fn track_stages(p: &Plan, part: Part) -> Result<()> {
    sql(
        "INSERT INTO instance_replica_resources (generation,staging,plan)
         SELECT ?1,0,?2 UNION ALL SELECT ?1,1,?2 WHERE ?3
         ON CONFLICT(generation,staging) DO UPDATE SET plan=excluded.plan",
    )?
    .bind(stage_key(p, part))
    .bind(serde_json::to_string(p).map_err(|_| laravel::Error::msg("invalid stage plan"))?)
    .bind(part == Part::Inner)
    .statement()
    .await?;
    Ok(())
}

/// Recheck the same obligation after acquiring the pair claim. A transfer may
/// have started or replaced this plan since the worker selected its batch.
pub async fn stage_retired(p: &Plan, part: Part) -> Result<bool> {
    Ok(!pending_for(Some((p, part))).await?.is_empty())
}

pub async fn stage_cleaned(p: &Plan, part: Part, staging: bool) -> Result<()> {
    sql(
        "DELETE FROM instance_replica_resources WHERE generation=?1 AND staging=?2
         AND json_extract(plan,'$.generation')=?3",
    )?
    .bind(stage_key(p, part))
    .bind(staging)
    .bind(p.generation.to_string())
    .delete()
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
    pub stage: Option<Part>,
    pub plan: Plan,
    pub staging: bool,
    pub identity: Option<Identity>,
}

/// Published generations can move only from current to previous to retired. Neither an
/// enable nor a retry can reselect a retired id. Source deletion removes both references.
pub async fn pending() -> Result<Vec<Resource>> {
    pending_for(None).await
}

// Intent belongs to one source. Keep the open-transfer fence as broad as the
// pair claim: a move can change the source while the destination is still busy.
async fn pending_for(stage: Option<(&Plan, Part)>) -> Result<Vec<Resource>> {
    sql(
        "SELECT g.generation,g.plan,g.staging,g.identity FROM instance_replica_resources g
         WHERE (?2 IS NULL OR (g.generation=?2 AND json_extract(g.plan,'$.generation')=?3))
         AND CASE WHEN g.generation GLOB 'inner-stage:*' OR g.generation GLOB 'root-stage:*' THEN
           NOT EXISTS (SELECT 1 FROM instance_replicas r WHERE r.enabled=1
             AND r.source_id=json_extract(g.plan,'$.instance_id')
             AND r.source=json_extract(g.plan,'$.source')
             AND r.destination=json_extract(g.plan,'$.destination'))
           AND NOT EXISTS (SELECT 1 FROM operations o WHERE o.kind=?1 AND o.status IN ('queued','running')
             AND o.node=json_extract(g.plan,'$.destination') AND json_extract(o.params,'$.enabled')=1
             AND json_extract(o.params,'$.source_instance_id')=json_extract(g.plan,'$.instance_id'))
         ELSE NOT EXISTS (SELECT 1 FROM operations o WHERE o.id=g.generation AND o.status IN ('queued','running'))
         AND (g.staging=1 OR NOT EXISTS (
             SELECT 1 FROM instance_replicas r WHERE r.enabled=1 AND
             (json_extract(r.verified,'$.generation')=g.generation
             OR json_extract(r.previous,'$.generation')=g.generation)))
         END ORDER BY g.staging DESC,g.generation",
    )?
    .bind(orbit_proto::action::INSTANCE_REPLICA)
    .bind(stage.map(|(p, part)| stage_key(p, part)))
    .bind(stage.map(|(p, _)| p.generation.to_string()))
    .select().await?.iter().map(|r| {
        let bad = || laravel::Error::msg("invalid replica cleanup record");
        let plan: Plan = serde_json::from_str(&r.try_get::<String>(1)?).map_err(|_|bad())?;
        let key = r.try_get::<String>(0)?;
        let stage = [Part::Inner, Part::Container].into_iter().find(|&part| key == stage_key(&plan, part));
        let staging = r.try_get(2)?;
        if (stage.is_none() && plan.generation.to_string() != key) || (stage == Some(Part::Container) && staging) { return Err(bad()); }
        Ok(Resource {
            stage, plan, staging,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[laravel::test(app = crate::testing::testing)]
    async fn stale_stage_receipts_cannot_forget_a_later_allocation_or_a_generation() {
        let mut p = Plan {
            generation: Uuid::new_v4(),
            instance_id: 42,
            source: "dev".into(),
            destination: "remote".into(),
            snapshot: "seed-abc1234".into(),
            source_ip: "192.168.10.1".parse().unwrap(),
            destination_ip: Some("192.168.10.2".parse().unwrap()),
            port: 8444,
            nested: Some(
                serde_json::from_value(serde_json::json!({
                    "api":"http://10.42.1.1:8080","nodes":["app-dev"]
                }))
                .unwrap(),
            ),
        };
        track(&p).await.unwrap();
        for part in [Part::Container, Part::Inner] {
            track_stages(&p, part).await.unwrap();
            let old = p.clone();
            p.generation = Uuid::new_v4();
            track_stages(&p, part).await.unwrap();
            assert!(!stage_retired(&old, part).await.unwrap());
            assert!(stage_retired(&p, part).await.unwrap());
            stage_cleaned(&old, part, false).await.unwrap();
            let pending = pending().await.unwrap();
            assert_eq!(pending.len(), if part == Part::Inner { 4 } else { 3 });
            assert!(
                pending
                    .iter()
                    .any(|r| r.stage == Some(part) && !r.staging && r.plan == p)
            );
            if part == Part::Inner {
                stage_cleaned(&p, part, true).await.unwrap();
            }
            stage_cleaned(&p, part, false).await.unwrap();
        }
        let remaining = pending().await.unwrap();
        assert_eq!(remaining.len(), 2);
        assert!(remaining.iter().all(|r| r.stage.is_none()));
    }
}
