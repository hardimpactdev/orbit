//! An operator selects one destination at a time. The Operation id fences every publication,
//! including a retry of the same version and an enable following a disable.
use std::collections::{BTreeMap, BTreeSet};

use orbit_proto::replica::{Identity, Plan, Verified};
use uuid::Uuid;

use super::{Result, instances::Instance, json_list, node_ids, sql};

/// The migration that gives the nodes of that moment their labels ([`labelled`]).
pub const LABELS_MIGRATION: &str = "2026_12_29_120000_replica_node_labels";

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
        "SELECT (SELECT name FROM nodes WHERE id = destination), (SELECT name FROM nodes WHERE id = source), cluster_id, enabled, intended_version, revision, operation_id,
                verified_version, verified, invalid FROM instance_replicas
         WHERE source_id = ?1 AND (?2 IS NULL OR destination = (SELECT id FROM nodes WHERE name = ?2)) ORDER BY (SELECT name FROM nodes WHERE id = destination)",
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
    sql("SELECT source_id, (SELECT name FROM nodes WHERE id = destination) FROM instance_replicas
         WHERE enabled = 1 AND (?1 IS NULL OR source = (SELECT id FROM nodes WHERE name = ?1) OR destination = (SELECT id FROM nodes WHERE name = ?1))
         ORDER BY source_id, (SELECT name FROM nodes WHERE id = destination)")?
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
         SELECT project_id, (SELECT id FROM nodes WHERE name = ?2), id, node, ?3, 1, seed_commit, seed_revision, ?4 FROM instances WHERE id=?1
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
    let row = sql("SELECT rowid, id, node, kind, params, status, result, error, created_at, finished_at, error_code
         FROM operations WHERE status IN ('queued','running') AND kind=?1 AND node=(SELECT id FROM nodes WHERE name = ?2)
         AND json_extract(params,'$.source_instance_id')=?3 AND json_extract(params,'$.enabled')=1
         LIMIT 1")?
        .bind(orbit_proto::action::INSTANCE_REPLICA)
        .bind(destination)
        .bind(id)
        .select_one()
        .await?;
    super::named_operation(row).await
}

/// Restore intent without lifting the disable's publication fence or advancing the revision.
pub async fn reenable(id: i64, destination: &str) -> Result<()> {
    sql("UPDATE instance_replicas SET enabled=1 WHERE source_id=?1 AND destination=(SELECT id FROM nodes WHERE name = ?2)")?
        .bind(id)
        .bind(destination)
        .update()
        .await?;
    Ok(())
}

pub async fn disable(id: i64, destination: &str, operation: Uuid) -> Result<()> {
    sql("UPDATE instance_replicas SET enabled=0, verified=NULL, previous=NULL, operation_id=?3 WHERE source_id=?1 AND destination=(SELECT id FROM nodes WHERE name = ?2)")?
        .bind(id).bind(destination).bind(operation.to_string()).update().await?;
    Ok(())
}

/// Only the still-selected Operation can replace the verified pointer. No old snapshot is overwritten.
pub async fn publish(id: i64, destination: &str, verified: &Verified) -> Result<bool> {
    let count=sql("UPDATE instance_replicas SET previous=verified, verified=?4, verified_version=intended_version
         WHERE source_id=?1 AND destination=(SELECT id FROM nodes WHERE name = ?2) AND operation_id=?3 AND enabled=1
           AND EXISTS (SELECT 1 FROM operations o WHERE o.id=?3 AND o.status='running')
           AND EXISTS (SELECT 1 FROM instances i WHERE i.id=?1 AND i.kind='development' AND i.status='active'
             AND (i.name='default' OR (i.name='default-aarch64' AND i.source_instance_id IS NULL))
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
    sql("UPDATE instance_replicas SET invalid=1 WHERE destination=(SELECT id FROM nodes WHERE name = ?1) AND operation_id=?2 AND enabled=1")?
        .bind(destination).bind(generation).update().await?;
    Ok(())
}

/// `plan` as the database keeps it: with the identities of its nodes, so what they still have to remove stays theirs
/// when they are renamed, or when another node takes their name.
pub async fn recorded(plan: &Plan) -> Result<Plan> {
    Ok(Plan {
        source: node_ids::require(&plan.source).await?.to_string(),
        destination: node_ids::require(&plan.destination).await?.to_string(),
        ..plan.clone()
    })
}

/// The [`recorded`] plan as the agents are told it: with the label of each node. An agent keeps the labels on its stages, and
/// finds a stage by them, so they stay when a node gets another name. A node from before the labels has the name it had
/// then, any other one its identity.
pub async fn labelled(recorded: &Plan) -> Result<Plan> {
    let label = async |node: &str| -> Result<String> {
        let label = sql("SELECT label FROM replica_node_labels WHERE node = ?1")?
            .bind(node)
            .scalar::<String>()
            .await?;
        Ok(label.unwrap_or_else(|| node.to_owned()))
    };
    Ok(Plan {
        source: label(&recorded.source).await?,
        destination: label(&recorded.destination).await?,
        ..recorded.clone()
    })
}

/// Register both ends in a single statement before the first allocation. No tickets or
/// credentials are in the plan. A Hub restart cannot orphan a superseded generation.
pub async fn track(plan: &Plan) -> Result<()> {
    let plan = &recorded(plan).await?;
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

/// A volume or container that outlives the generations it serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// The destination's container of one pair.
    Root,
    /// The destination's inner volume of one pair.
    Inner,
    /// The source's one inner volume for all destinations of a default.
    Source,
    /// The source's inner volume for one destination, which an agent without a shared stage makes.
    LegacySource,
}

/// The destination in the envelope of a shared source stage's record. It is no valid Node name, so no Node ever has it.
const NOWHERE: &str = "inner-source-stage/";

impl Stage {
    const ALL: [Self; 4] = [Self::Root, Self::Inner, Self::Source, Self::LegacySource];

    /// Whether the stage lives on the source.
    fn on_source(self) -> bool {
        matches!(self, Self::Source | Self::LegacySource)
    }

    /// The side its record has. Only the legacy source stage was ever recorded as a pair's other side.
    fn side(self) -> bool {
        self == Self::LegacySource
    }

    /// Generation keys are random UUIDs. A persistent stage instead has one key: per default and source for the shared
    /// source stage, per pair for the others. The latest plan is kept, so a stale receipt cannot retire a re-enabled
    /// pair. `p` is the plan as it is [`recorded`].
    fn key(self, p: &Plan) -> String {
        let pair = || serde_json::json!([p.instance_id, p.source, p.destination]);
        match self {
            Self::Root => format!("root-stage:{}", pair()),
            Self::Inner | Self::LegacySource => format!("inner-stage:{}", pair()),
            Self::Source => shared_generation(p).to_string(),
        }
    }

    /// What its record stores of the [`recorded`] plan.
    ///
    /// A Hub from before the shared stage can run on this database after a binary rollback. It fails its whole cleanup
    /// on a key it does not know, and forgets a record once a Node acknowledges its cleanup. So the shared stage's
    /// record reads there as a retired generation on a Node that is never online: such a Hub keeps it, sends nothing
    /// for it and goes on with the others. The real plan is in `shared_source_stage`, which only this version reads.
    fn record(self, p: &Plan) -> Result<String> {
        let encoded = if self == Self::Source {
            serde_json::to_value(Plan {
                generation: shared_generation(p),
                destination: NOWHERE.into(),
                ..p.clone()
            })
            .map(|mut envelope| {
                envelope["shared_source_stage"] = serde_json::json!(p);
                envelope.to_string()
            })
        } else {
            serde_json::to_string(p)
        };
        encoded.map_err(|_| laravel::Error::msg("invalid stage plan"))
    }
}

fn shared_generation(p: &Plan) -> Uuid {
    use sha2::{Digest as _, Sha256};
    let name = serde_json::json!(["inner-source-stage", p.instance_id, p.source]).to_string();
    let digest: [u8; 32] = Sha256::digest(name).into();
    uuid::Builder::from_custom_bytes(digest[..16].try_into().expect("16 of 32 bytes")).into_uuid()
}

/// What a row of `instance_replica_resources` holds.
pub(super) struct Recorded {
    stage: Option<Stage>,
    /// With its nodes as the row names them.
    pub(super) plan: Plan,
}

impl Recorded {
    pub(super) fn read(key: &str, side: bool, plan: &str) -> Result<Self> {
        let bad = || laravel::Error::msg("invalid replica cleanup record");
        let mut record: serde_json::Value = serde_json::from_str(plan).map_err(|_| bad())?;
        let shared = record
            .get_mut("shared_source_stage")
            .map(serde_json::Value::take);
        let is_shared = shared.is_some();
        let plan: Plan = serde_json::from_value(shared.unwrap_or(record)).map_err(|_| bad())?;
        let stage = Stage::ALL.into_iter().find(|s| {
            (*s == Stage::Source) == is_shared && s.side() == side && s.key(&plan) == key
        });
        if stage.is_none() && plan.generation.to_string() != key {
            return Err(bad());
        }
        Ok(Self { stage, plan })
    }

    /// The key and content of the row for the same resource of `plan`, which only names its nodes otherwise.
    pub(super) fn with(&self, plan: &Plan) -> Result<(String, String)> {
        Ok(match self.stage {
            Some(stage) => (stage.key(plan), stage.record(plan)?),
            None => (
                plan.generation.to_string(),
                serde_json::to_string(plan)
                    .map_err(|_| laravel::Error::msg("invalid replica plan"))?,
            ),
        })
    }
}

pub async fn track_stage(p: &Plan, stage: Stage) -> Result<()> {
    let p = &recorded(p).await?;
    sql(
        "INSERT INTO instance_replica_resources (generation,staging,plan) VALUES (?1,?2,?3)
         ON CONFLICT(generation,staging) DO UPDATE SET plan=excluded.plan",
    )?
    .bind(stage.key(p))
    .bind(stage.side())
    .bind(stage.record(p)?)
    .statement()
    .await?;
    Ok(())
}

/// The last version each enabled destination of `source` verified. The source stage keeps their seeds.
pub async fn ancestors(id: i64, source: &str) -> Result<Vec<String>> {
    sql("SELECT DISTINCT verified_version FROM instance_replicas
         WHERE source_id=?1 AND source=(SELECT id FROM nodes WHERE name = ?2) AND enabled=1 AND verified_version IS NOT NULL
         ORDER BY verified_version")?
    .bind(id)
    .bind(source)
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect()
}

/// Recheck the same obligation after acquiring the stage's claim. A transfer may
/// have started or replaced this plan since the worker selected its batch. `p` is [`Resource::recorded`].
pub async fn stage_retired(p: &Plan, stage: Stage) -> Result<bool> {
    Ok(!pending_for(Some((p, stage))).await?.is_empty())
}

/// `p` is [`Resource::recorded`].
pub async fn stage_cleaned(p: &Plan, stage: Stage) -> Result<()> {
    sql(
        "DELETE FROM instance_replica_resources WHERE generation=?1 AND staging=?2
         AND coalesce(json_extract(plan,'$.shared_source_stage.generation'),json_extract(plan,'$.generation'))=?3",
    )?
    .bind(stage.key(p))
    .bind(stage.side())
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
    pub stage: Option<Stage>,
    /// With the current names of the nodes, and the last ones of those that are gone.
    pub plan: Plan,
    /// The plan as the database keeps it ([`recorded`]). An agent is told it with the nodes' labels ([`labelled`]).
    pub recorded: Plan,
    /// Whether it is on the source.
    pub staging: bool,
    pub identity: Option<Identity>,
}

impl Resource {
    /// The node that has it: what it is called in [`Self::plan`] and who it is.
    #[must_use]
    pub fn node(&self) -> (&str, &str) {
        if self.staging {
            (&self.plan.source, &self.recorded.source)
        } else {
            (&self.plan.destination, &self.recorded.destination)
        }
    }

    /// Whether the node that has it is still there and called so. Another node by that name has nothing to remove.
    pub async fn deliverable(&self) -> Result<bool> {
        let (name, id) = self.node();
        Ok(
            sql("SELECT EXISTS (SELECT 1 FROM nodes WHERE id = ?1 AND name = ?2)")?
                .bind(id)
                .bind(name)
                .scalar::<bool>()
                .await?
                .unwrap_or(false),
        )
    }
}

/// Published generations can move only from current to previous to retired. Neither an
/// enable nor a retry can reselect a retired id. Source deletion removes both references.
pub async fn pending() -> Result<Vec<Resource>> {
    pending_for(None).await
}

// Intent belongs to one source. Keep the open-transfer fence as broad as the
// claim: a move can change the source while the destination is still busy.
// The shared source stage waits for every destination. A legacy source stage also retires
// while its pair stays enabled, once the source has a shared stage in its place.
async fn pending_for(stage: Option<(&Plan, Stage)>) -> Result<Vec<Resource>> {
    let mut resources: Vec<Resource> = sql(
        "SELECT g.generation,g.plan,g.staging,g.identity FROM instance_replica_resources g
         WHERE (?2 IS NULL OR (g.generation=?2 AND g.staging=?4 AND coalesce(json_extract(g.plan,'$.shared_source_stage.generation'),json_extract(g.plan,'$.generation'))=?3))
         AND CASE WHEN json_extract(g.plan,'$.shared_source_stage') IS NOT NULL THEN
           NOT EXISTS (SELECT 1 FROM instance_replicas r WHERE r.enabled=1
             AND r.source_id=json_extract(g.plan,'$.instance_id')
             AND r.source=json_extract(g.plan,'$.source'))
           AND NOT EXISTS (SELECT 1 FROM operations o WHERE o.kind=?1 AND o.status IN ('queued','running')
             AND json_extract(o.params,'$.enabled')=1
             AND json_extract(o.params,'$.source_instance_id')=json_extract(g.plan,'$.instance_id'))
         WHEN g.generation GLOB 'inner-stage:*' OR g.generation GLOB 'root-stage:*' THEN
           (NOT EXISTS (SELECT 1 FROM instance_replicas r WHERE r.enabled=1
             AND r.source_id=json_extract(g.plan,'$.instance_id')
             AND r.source=json_extract(g.plan,'$.source')
             AND r.destination=json_extract(g.plan,'$.destination'))
            OR (g.staging=1 AND EXISTS (SELECT 1 FROM instance_replica_resources s
             WHERE json_extract(s.plan,'$.shared_source_stage') IS NOT NULL
             AND json_extract(s.plan,'$.instance_id')=json_extract(g.plan,'$.instance_id')
             AND json_extract(s.plan,'$.source')=json_extract(g.plan,'$.source'))))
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
    .bind(stage.map(|(p, stage)| stage.key(p)))
    .bind(stage.map(|(p, _)| p.generation.to_string()))
    .bind(stage.map(|(_, stage)| stage.side()))
    .select()
    .await?
    .iter()
    .map(|r| {
        let side: bool = r.try_get(2)?;
        let Recorded { stage, plan } =
            Recorded::read(&r.try_get::<String>(0)?, side, &r.try_get::<String>(1)?)?;
        Ok(Resource {
            stage,
            recorded: plan.clone(),
            plan,
            staging: stage.map_or(side, Stage::on_source),
            identity: r
                .try_get::<Option<String>>(3)?
                .map(|s| {
                    serde_json::from_str(&s)
                        .map_err(|_| laravel::Error::msg("invalid replica cleanup record"))
                })
                .transpose()?,
        })
    })
    .collect::<Result<_>>()?;
    let ids: BTreeSet<&str> = resources
        .iter()
        .flat_map(|r| [r.recorded.source.as_str(), &r.recorded.destination])
        .collect();
    let names: BTreeMap<String, String> =
        sql("SELECT id, name FROM node_names WHERE id IN (SELECT value FROM json_each(?1))")?
            .bind(json_list(&ids)?)
            .select()
            .await?
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect::<Result<_>>()?;
    for Resource { plan, .. } in &mut resources {
        for end in [&mut plan.source, &mut plan.destination] {
            if let Some(name) = names.get(end) {
                end.clone_from(name);
            }
        }
    }
    Ok(resources)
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
    use crate::testing::{before_node_ids, ensure_node};

    #[laravel::test(app = crate::testing::testing)]
    async fn stale_stage_receipts_cannot_forget_a_later_allocation_or_a_generation() {
        ensure_node("dev").await;
        ensure_node("remote").await;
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
        for stage in Stage::ALL {
            track_stage(&p, stage).await.unwrap();
            let old = recorded(&p).await.unwrap();
            p.generation = Uuid::new_v4();
            track_stage(&p, stage).await.unwrap();
            let new = recorded(&p).await.unwrap();
            assert!(!stage_retired(&old, stage).await.unwrap());
            assert!(stage_retired(&new, stage).await.unwrap());
            stage_cleaned(&old, stage).await.unwrap();
            let pending = pending().await.unwrap();
            assert_eq!(pending.len(), 3);
            assert!(
                pending
                    .iter()
                    .any(|r| r.stage == Some(stage) && r.plan == p && r.recorded == new)
            );
            stage_cleaned(&new, stage).await.unwrap();
        }
        let remaining = pending().await.unwrap();
        assert_eq!(remaining.len(), 2);
        assert!(remaining.iter().all(|r| r.stage.is_none()));
    }

    /// The rows an earlier Hub recorded per pair, as they are in its database before the upgrade.
    #[laravel::test(app = crate::testing::testing)]
    async fn rows_of_an_earlier_hub_decode_as_legacy_and_their_receipts_never_name_the_shared_stage()
     {
        let plan = |destination: &str| {
            serde_json::json!({
                "generation": Uuid::new_v4(), "instance_id": 42, "source": "beast", "destination": destination,
                "snapshot": "seed-abc1234", "source_ip": "192.168.10.1", "destination_ip": "192.168.10.2",
                "port": 8444, "nested": {"api":"http://10.42.1.1:8080","nodes":["app-dev"]}
            })
        };
        for node in ["beast", "shark", "sabre"] {
            ensure_node(node).await;
        }
        before_node_ids().await;
        for destination in ["shark", "sabre"] {
            sql("INSERT INTO instance_replica_resources (generation,staging,plan) VALUES (?1,0,?2),(?1,1,?2)")
                .unwrap()
                .bind(format!(r#"inner-stage:[42,"beast","{destination}"]"#))
                .bind(plan(destination).to_string())
                .statement()
                .await
                .unwrap();
        }
        crate::app::migrate().await.unwrap();
        let stages = |rows: &[Resource]| rows.iter().map(|r| r.stage.unwrap()).collect::<Vec<_>>();
        let rows = pending().await.unwrap();
        let (legacy, inner) = (Stage::LegacySource, Stage::Inner);
        assert_eq!(stages(&rows), [legacy, legacy, inner, inner]);

        let shark = rows.iter().find(|r| r.plan.destination == "shark").unwrap();
        track_stage(&shark.plan, Stage::Source).await.unwrap();
        stage_cleaned(&shark.recorded, legacy).await.unwrap();
        let rows = pending().await.unwrap();
        assert_eq!(rows.len(), 4);
        let find = |stage| rows.iter().find(|r| r.stage == Some(stage)).unwrap();
        assert_eq!(find(legacy).plan.destination, "sabre");
        assert!(find(Stage::Source).staging);
        stage_cleaned(&find(Stage::Source).recorded, Stage::Source)
            .await
            .unwrap();
        assert_eq!(stages(&pending().await.unwrap()), [legacy, inner, inner]);
    }

    /// What the last Hub without a shared stage, which knew nodes by their names, selects for cleanup (its `pending_for(None)` and decoding, verbatim in
    /// substance): each record's plan and side, or the error that ended its whole cleanup.
    async fn previous_hub_pending() -> std::result::Result<Vec<(String, Plan, bool)>, String> {
        sql(
            "SELECT g.generation,g.plan,g.staging,g.identity FROM instance_replica_resources g
             WHERE CASE WHEN g.generation GLOB 'inner-stage:*' OR g.generation GLOB 'root-stage:*' THEN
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
        )
        .unwrap()
        .bind(orbit_proto::action::INSTANCE_REPLICA)
        .select()
        .await
        .unwrap()
        .iter()
        .map(|r| {
            let key = r.try_get::<String>(0).unwrap();
            let plan: Plan = serde_json::from_str(&r.try_get::<String>(1).unwrap())
                .map_err(|_| format!("plan of {key}"))?;
            let staging: bool = r.try_get(2).unwrap();
            let pair = serde_json::json!([plan.instance_id, plan.source, plan.destination]);
            let inner = key == format!("inner-stage:{pair}");
            let root = key == format!("root-stage:{pair}");
            if (!inner && !root && plan.generation.to_string() != key) || (root && staging) {
                return Err(format!("invalid replica cleanup record {key}"));
            }
            Ok((key, plan, staging))
        })
        .collect()
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_rolled_back_hub_cleans_up_around_the_shared_stage_and_never_forgets_it() {
        let p: Plan = serde_json::from_value(serde_json::json!({
            "generation": Uuid::new_v4(), "instance_id": 42, "source": "beast", "destination": "shark",
            "snapshot": "seed-abc1234", "source_ip": "192.168.10.1", "destination_ip": "192.168.10.2",
            "port": 8444, "nested": {"api":"http://10.42.1.1:8080","nodes":["app-dev"]}
        }))
        .unwrap();
        for node in ["beast", "shark"] {
            ensure_node(node).await;
        }
        // A shared refresh as this Hub records it.
        track(&p).await.unwrap();
        for stage in [Stage::Root, Stage::Inner, Stage::Source] {
            track_stage(&p, stage).await.unwrap();
        }
        before_node_ids().await;
        // The previous Hub reads every record. It has a Node to ask for all but the shared stage, and forgets what
        // the Nodes acknowledge.
        let online = |node: &str| ["beast", "shark"].contains(&node);
        let selected = previous_hub_pending().await.unwrap();
        assert_eq!(selected.len(), 5);
        let mut left = Vec::new();
        for (key, plan, staging) in selected {
            if online(if staging {
                &plan.source
            } else {
                &plan.destination
            }) {
                sql("DELETE FROM instance_replica_resources WHERE generation=?1 AND staging=?2")
                    .unwrap()
                    .bind(key)
                    .bind(staging)
                    .delete()
                    .await
                    .unwrap();
            } else {
                left.push(plan);
            }
        }
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].destination, NOWHERE);
        assert!(!crate::api::valid_node_name(NOWHERE));
        assert_ne!(left[0].generation, p.generation);

        // Forward again, the obligation is intact.
        crate::app::migrate().await.unwrap();
        let rows = pending().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].stage, Some(Stage::Source));
        assert!(rows[0].staging && rows[0].plan == p);
        let kept = &rows[0].recorded;
        assert_eq!(*kept, recorded(&p).await.unwrap());
        assert!(stage_retired(kept, Stage::Source).await.unwrap());
        stage_cleaned(kept, Stage::Source).await.unwrap();
        assert!(pending().await.unwrap().is_empty());
    }

    /// What a node that is gone has to remove stays its own on the way to the identities and back, also when both nodes
    /// had the same name and so the same stage.
    #[laravel::test(app = crate::testing::testing)]
    async fn what_a_node_has_to_remove_is_no_other_node_s_that_takes_its_name() {
        let plan = |generation: Uuid| -> Plan {
            serde_json::from_value(serde_json::json!({
                "generation": generation, "instance_id": 42, "source": "beast", "destination": "shark",
                "snapshot": "seed-abc1234", "source_ip": "192.168.10.1", "destination_ip": "192.168.10.2",
                "port": 8444, "nested": {"api":"http://10.42.1.1:8080","nodes":["app-dev"]}
            }))
            .unwrap()
        };
        let replace = async || {
            sql("DELETE FROM nodes WHERE name = 'shark'")
                .unwrap()
                .delete()
                .await
                .unwrap();
            ensure_node("shark").await;
        };
        ensure_node("beast").await;
        ensure_node("shark").await;
        let first = plan(Uuid::new_v4());
        let old = recorded(&first).await.unwrap();
        track_stage(&first, Stage::Root).await.unwrap();
        replace().await;
        let second = plan(Uuid::new_v4());
        let new = recorded(&second).await.unwrap();
        assert_eq!(old.source, new.source);
        assert_ne!(old.destination, new.destination);
        track_stage(&second, Stage::Root).await.unwrap();
        let read = async || {
            let mut rows = Vec::new();
            for r in pending().await.unwrap() {
                rows.push((r.recorded.clone(), r.deliverable().await.unwrap()));
            }
            rows.sort_by_key(|(_, deliverable)| *deliverable);
            rows
        };
        assert_eq!(read().await, [(old.clone(), false), (new.clone(), true)]);

        sql("UPDATE nodes SET name = 'whale' WHERE name = 'shark'")
            .unwrap()
            .update()
            .await
            .unwrap();
        let rows = pending().await.unwrap();
        let live = rows.iter().find(|r| r.recorded == new).unwrap();
        assert_eq!(live.node(), ("whale", new.destination.as_str()));
        assert!(live.deliverable().await.unwrap());
        sql("UPDATE nodes SET name = 'shark' WHERE name = 'whale'")
            .unwrap()
            .update()
            .await
            .unwrap();

        // Back in a release that knows only names, and forward: the one that is gone keeps an identity nobody has.
        before_node_ids().await;
        crate::app::migrate().await.unwrap();
        let shark = node_ids::require("shark").await.unwrap().to_string();
        let rows = read().await;
        assert_eq!(rows.len(), 2);
        assert_eq!(
            (&rows[0].0.destination, rows[0].1),
            (&old.destination, false)
        );
        assert_eq!((&rows[1].0.destination, rows[1].1), (&shark, true));
        assert_eq!(rows[1].0.generation, second.generation);

        // A plan an earlier node of the name left, by the time of its Operation.
        before_node_ids().await;
        sql("DELETE FROM instance_replica_resources")
            .unwrap()
            .delete()
            .await
            .unwrap();
        let generation = Uuid::new_v4();
        sql(
            "INSERT INTO operations (id, node, kind, params, status, created_at)
             VALUES (?1, 'shark', 'instance.replica', '{}', 'failed', '2020-01-01 00:00:00+00:00')",
        )
        .unwrap()
        .bind(generation.to_string())
        .statement()
        .await
        .unwrap();
        sql(
            "INSERT INTO instance_replica_resources (generation, staging, plan) VALUES (?1, 0, ?2)",
        )
        .unwrap()
        .bind(generation.to_string())
        .bind(serde_json::json!(plan(generation)).to_string())
        .statement()
        .await
        .unwrap();
        crate::app::migrate().await.unwrap();
        let rows = read().await;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].0.destination.as_str(), rows[0].1),
            ("shark", false)
        );
    }
}
