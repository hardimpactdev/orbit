//! Durable, strictly non-secret ownership, intent, and quarantine records for bounded single-job
//! GitHub Actions Scale Set proofs (`ci.scaleset_proof`).

use chrono::{DateTime, Utc};
use laravel::db::Row;
use uuid::Uuid;

use super::{Result, sql, time, ts};

/// Durable lifecycle phase of one bounded Scale Set proof.
///
/// Only `Cleaned` releases single-proof admission; `Quarantined` and every in-progress phase keep
/// admission blocked across Hub restarts. `Cleaned` is written ONLY when both Hub teardown and
/// explicit assignment-bound Orbit Agent cleanup have been verified — there is no blanket override
/// or force-clear operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Admitted,
    CreatingScaleSet,
    ScaleSetCreated,
    CreatingSession,
    SessionCreated,
    AcquiringJob,
    GeneratingJit,
    DispatchingOrder,
    WaitingCompletion,
    TearingDown,
    Cleaned,
    Quarantined,
}

impl Phase {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => "admitted",
            Self::CreatingScaleSet => "creating_scale_set",
            Self::ScaleSetCreated => "scale_set_created",
            Self::CreatingSession => "creating_session",
            Self::SessionCreated => "session_created",
            Self::AcquiringJob => "acquiring_job",
            Self::GeneratingJit => "generating_jit",
            Self::DispatchingOrder => "dispatching_order",
            Self::WaitingCompletion => "waiting_completion",
            Self::TearingDown => "tearing_down",
            Self::Cleaned => "cleaned",
            Self::Quarantined => "quarantined",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "admitted" => Self::Admitted,
            "creating_scale_set" => Self::CreatingScaleSet,
            "scale_set_created" => Self::ScaleSetCreated,
            "creating_session" => Self::CreatingSession,
            "session_created" => Self::SessionCreated,
            "acquiring_job" => Self::AcquiringJob,
            "generating_jit" => Self::GeneratingJit,
            "dispatching_order" => Self::DispatchingOrder,
            "waiting_completion" => Self::WaitingCompletion,
            "tearing_down" => Self::TearingDown,
            "cleaned" => Self::Cleaned,
            "quarantined" => Self::Quarantined,
            _ => return None,
        })
    }

    /// Whether Hub may have already attempted `POST /runnerscalesets`.
    #[must_use]
    pub const fn may_have_created_scale_set(self) -> bool {
        !matches!(self, Self::Admitted)
    }

    /// Whether Hub may have already attempted `POST /generatejitconfig`.
    #[must_use]
    pub const fn may_have_generated_jit(self) -> bool {
        matches!(
            self,
            Self::GeneratingJit
                | Self::DispatchingOrder
                | Self::WaitingCompletion
                | Self::TearingDown
                | Self::Quarantined
        )
    }

    /// Whether Hub may have already dispatched `ci.scaleset_run` to the Orbit Agent.
    #[must_use]
    pub const fn may_have_dispatched_order(self) -> bool {
        matches!(
            self,
            Self::DispatchingOrder
                | Self::WaitingCompletion
                | Self::TearingDown
                | Self::Quarantined
        )
    }
}

/// Strictly non-secret durable ownership and intent record for one Scale Set proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofRecord {
    pub operation_id: Uuid,
    pub run_id: String,
    pub node: String,
    pub organization: String,
    pub installation_id: i64,
    pub repository: String,
    pub repository_id: i64,
    pub scale_set_name: String,
    pub runner_group_id: i64,
    pub owner_name: String,
    pub scale_set_id: Option<i64>,
    pub session_id: Option<String>,
    pub runner_request_id: Option<i64>,
    pub runner_name: Option<String>,
    pub container_name: Option<String>,
    pub image_alias: String,
    pub image_fingerprint: String,
    pub runner_id: Option<i64>,
    pub order_id: Option<String>,
    pub phase: Phase,
    pub hub_cleanup_verified: bool,
    pub agent_cleanup_verified: bool,
    pub quarantine_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Non-secret initial record inserted atomically with the `ci.scaleset_proof` Operation.
#[derive(Debug, Clone)]
pub struct NewProofRecord<'a> {
    pub operation_id: Uuid,
    pub run_id: &'a str,
    pub node: &'a str,
    pub organization: &'a str,
    pub installation_id: i64,
    pub repository: &'a str,
    pub repository_id: i64,
    pub scale_set_name: &'a str,
    pub runner_group_id: i64,
    pub owner_name: &'a str,
    pub image_alias: &'a str,
    pub image_fingerprint: &'a str,
}

macro_rules! proof_columns {
    () => {
        "operation_id, run_id, COALESCE((SELECT name FROM nodes WHERE id = node), \
         CASE phase WHEN 'cleaned' THEN (SELECT name FROM node_names WHERE id = node) END, node), organization, installation_id, repository, \
         repository_id, scale_set_name, runner_group_id, owner_name, scale_set_id, session_id, \
         runner_request_id, runner_name, container_name, image_alias, image_fingerprint, runner_id, \
         order_id, phase, hub_cleanup_verified, agent_cleanup_verified, quarantine_reason, \
         created_at, updated_at"
    };
}

fn decode_row(r: &Row) -> Result<ProofRecord> {
    let op_raw: String = r.try_get(0)?;
    let operation_id = op_raw
        .parse()
        .map_err(|err| laravel::Error::msg(format!("invalid operation_id {op_raw:?}: {err}")))?;
    let phase_raw: String = r.try_get(19)?;
    let phase = Phase::parse(&phase_raw)
        .ok_or_else(|| laravel::Error::msg(format!("unknown scaleset phase {phase_raw:?}")))?;
    Ok(ProofRecord {
        operation_id,
        run_id: r.try_get(1)?,
        node: r.try_get(2)?,
        organization: r.try_get(3)?,
        installation_id: r.try_get(4)?,
        repository: r.try_get(5)?,
        repository_id: r.try_get(6)?,
        scale_set_name: r.try_get(7)?,
        runner_group_id: r.try_get(8)?,
        owner_name: r.try_get(9)?,
        scale_set_id: r.try_get(10)?,
        session_id: r.try_get(11)?,
        runner_request_id: r.try_get(12)?,
        runner_name: r.try_get(13)?,
        container_name: r.try_get(14)?,
        image_alias: r.try_get(15)?,
        image_fingerprint: r.try_get(16)?,
        runner_id: r.try_get(17)?,
        order_id: r.try_get(18)?,
        phase,
        hub_cleanup_verified: r.try_get::<i64>(20)? != 0,
        agent_cleanup_verified: r.try_get::<i64>(21)? != 0,
        quarantine_reason: r.try_get(22)?,
        created_at: time(r, 23)?,
        updated_at: time(r, 24)?,
    })
}

/// Returns the single non-cleaned (in-progress or quarantined) Scale Set proof record, if any.
pub async fn active_or_quarantined() -> Result<Option<ProofRecord>> {
    sql(concat!(
        "SELECT ",
        proof_columns!(),
        " FROM ci_scaleset_proofs WHERE phase != 'cleaned' LIMIT 1"
    ))?
    .select_one()
    .await?
    .as_ref()
    .map(decode_row)
    .transpose()
}

/// Returns the durable Scale Set proof record for `operation_id`.
pub async fn get(operation_id: Uuid) -> Result<Option<ProofRecord>> {
    sql(concat!(
        "SELECT ",
        proof_columns!(),
        " FROM ci_scaleset_proofs WHERE operation_id = ?1"
    ))?
    .bind(operation_id.to_string())
    .select_one()
    .await?
    .as_ref()
    .map(decode_row)
    .transpose()
}

/// Inserts a new `admitted` Scale Set proof record. Enforced single-active by SQLite's partial
/// unique index.
pub async fn insert(rec: &NewProofRecord<'_>, now: DateTime<Utc>) -> Result<()> {
    let now = ts(now);
    sql("INSERT INTO ci_scaleset_proofs (
            operation_id, run_id, slot, node, organization, installation_id, repository,
            repository_id, scale_set_name, runner_group_id, owner_name, image_alias,
            image_fingerprint, phase, hub_cleanup_verified, agent_cleanup_verified,
            created_at, updated_at
        ) VALUES (?1, ?2, 1, (SELECT id FROM nodes WHERE name = ?3), ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 0, 0, ?14, ?14)")?
    .bind(rec.operation_id.to_string())
    .bind(rec.run_id)
    .bind(rec.node)
    .bind(rec.organization)
    .bind(rec.installation_id)
    .bind(rec.repository)
    .bind(rec.repository_id)
    .bind(rec.scale_set_name)
    .bind(rec.runner_group_id)
    .bind(rec.owner_name)
    .bind(rec.image_alias)
    .bind(rec.image_fingerprint)
    .bind(Phase::Admitted.as_str())
    .bind(&now)
    .insert()
    .await?;
    Ok(())
}

/// Persists a phase transition before a side effect.
pub async fn set_phase(operation_id: Uuid, phase: Phase, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE ci_scaleset_proofs SET phase = ?2, updated_at = ?3 WHERE operation_id = ?1")?
        .bind(operation_id.to_string())
        .bind(phase.as_str())
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

/// Persists the returned Scale Set ID immediately after `create_scale_set` succeeds.
pub async fn record_scale_set_id(
    operation_id: Uuid,
    scale_set_id: i64,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE ci_scaleset_proofs
         SET scale_set_id = ?2, phase = ?3, updated_at = ?4
         WHERE operation_id = ?1")?
    .bind(operation_id.to_string())
    .bind(scale_set_id)
    .bind(Phase::ScaleSetCreated.as_str())
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Persists the returned session ID immediately after `create_session` succeeds.
pub async fn record_session_id(
    operation_id: Uuid,
    session_id: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE ci_scaleset_proofs
         SET session_id = ?2, phase = ?3, updated_at = ?4
         WHERE operation_id = ?1")?
    .bind(operation_id.to_string())
    .bind(session_id)
    .bind(Phase::SessionCreated.as_str())
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Persists the correlated `runner_request_id` before calling `acquirejobs`.
pub async fn record_acquiring_job(
    operation_id: Uuid,
    runner_request_id: i64,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE ci_scaleset_proofs
         SET runner_request_id = ?2, phase = ?3, updated_at = ?4
         WHERE operation_id = ?1")?
    .bind(operation_id.to_string())
    .bind(runner_request_id)
    .bind(Phase::AcquiringJob.as_str())
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Persists the deterministic `runner_name` and `container_name` BEFORE calling
/// `generatejitconfig`.
pub async fn record_generating_jit(
    operation_id: Uuid,
    runner_name: &str,
    container_name: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE ci_scaleset_proofs
         SET runner_name = ?2, container_name = ?3, phase = ?4, updated_at = ?5
         WHERE operation_id = ?1")?
    .bind(operation_id.to_string())
    .bind(runner_name)
    .bind(container_name)
    .bind(Phase::GeneratingJit.as_str())
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Persists the returned `runner_id` and deterministic `order_id` BEFORE calling `send_order`.
pub async fn record_dispatching_order(
    operation_id: Uuid,
    runner_id: i64,
    order_id: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE ci_scaleset_proofs
         SET runner_id = ?2, order_id = ?3, phase = ?4, updated_at = ?5
         WHERE operation_id = ?1")?
    .bind(operation_id.to_string())
    .bind(runner_id)
    .bind(order_id)
    .bind(Phase::DispatchingOrder.as_str())
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Records that Orbit Agent container cleanup has been verified (or that no container was created).
pub async fn mark_agent_cleanup_verified(
    operation_id: Uuid,
    next_phase: Option<Phase>,
    now: DateTime<Utc>,
) -> Result<()> {
    if let Some(phase) = next_phase {
        sql("UPDATE ci_scaleset_proofs
             SET agent_cleanup_verified = 1, phase = ?2, updated_at = ?3
             WHERE operation_id = ?1")?
        .bind(operation_id.to_string())
        .bind(phase.as_str())
        .bind(ts(now))
        .update()
        .await?;
    } else {
        sql("UPDATE ci_scaleset_proofs
             SET agent_cleanup_verified = 1, updated_at = ?2
             WHERE operation_id = ?1")?
        .bind(operation_id.to_string())
        .bind(ts(now))
        .update()
        .await?;
    }
    Ok(())
}

/// Marks the proof fully cleaned on BOTH Hub and Orbit Agent, releasing single-proof admission.
pub async fn mark_cleaned(operation_id: Uuid, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE ci_scaleset_proofs
         SET phase = ?2, hub_cleanup_verified = 1, agent_cleanup_verified = 1,
             quarantine_reason = NULL, updated_at = ?3
         WHERE operation_id = ?1")?
    .bind(operation_id.to_string())
    .bind(Phase::Cleaned.as_str())
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Conditionally transitions an unchanged, quarantined, pre-JIT Scale Set proof row to `cleaned`
/// after Hub teardown has positively proven absence of the persisted Scale Set and session.
///
/// Enforces every immutable identity field, NULL pre-JIT columns, `phase = 'quarantined'`,
/// `hub_cleanup_verified = 0`, `agent_cleanup_verified = 1`, and unchanged `quarantine_reason`
/// directly in the SQL `WHERE` clause, returning `Ok(true)` ONLY when exactly one row matched.
pub async fn release_quarantined_pre_jit(
    expected: &ProofRecord,
    now: DateTime<Utc>,
) -> Result<bool> {
    let (Some(scale_set_id), Some(session_id), Some(quarantine_reason)) = (
        expected.scale_set_id,
        expected.session_id.as_deref(),
        expected.quarantine_reason.as_deref(),
    ) else {
        return Ok(false);
    };
    if expected.phase != Phase::Quarantined
        || expected.hub_cleanup_verified
        || !expected.agent_cleanup_verified
        || expected.runner_request_id.is_some()
        || expected.runner_name.is_some()
        || expected.container_name.is_some()
        || expected.runner_id.is_some()
        || expected.order_id.is_some()
    {
        return Ok(false);
    }
    let changed = sql("UPDATE ci_scaleset_proofs
         SET phase = ?2,
             hub_cleanup_verified = 1,
             agent_cleanup_verified = 1,
             quarantine_reason = NULL,
             updated_at = ?3
         WHERE operation_id = ?1
           AND run_id = ?4
           AND node = (SELECT id FROM nodes WHERE name = ?5)
           AND organization = ?6
           AND installation_id = ?7
           AND repository = ?8
           AND repository_id = ?9
           AND scale_set_name = ?10
           AND runner_group_id = ?11
           AND owner_name = ?12
           AND scale_set_id = ?13
           AND session_id = ?14
           AND image_alias = ?15
           AND image_fingerprint = ?16
           AND runner_request_id IS NULL
           AND runner_name IS NULL
           AND container_name IS NULL
           AND runner_id IS NULL
           AND order_id IS NULL
           AND phase = ?17
           AND hub_cleanup_verified = 0
           AND agent_cleanup_verified = 1
           AND quarantine_reason = ?18")?
    .bind(expected.operation_id.to_string())
    .bind(Phase::Cleaned.as_str())
    .bind(ts(now))
    .bind(&expected.run_id)
    .bind(&expected.node)
    .bind(&expected.organization)
    .bind(expected.installation_id)
    .bind(&expected.repository)
    .bind(expected.repository_id)
    .bind(&expected.scale_set_name)
    .bind(expected.runner_group_id)
    .bind(&expected.owner_name)
    .bind(scale_set_id)
    .bind(session_id)
    .bind(&expected.image_alias)
    .bind(&expected.image_fingerprint)
    .bind(Phase::Quarantined.as_str())
    .bind(quarantine_reason)
    .update()
    .await?;
    Ok(changed == 1)
}

/// Quarantines a proof whose outcome or cleanup verification is ambiguous or failed.
/// Keeps single-proof admission blocked across Hub restarts.
pub async fn mark_quarantined(
    operation_id: Uuid,
    hub_cleanup_verified: bool,
    agent_cleanup_verified: bool,
    reason: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let reason = orbit_redact::redact_credentials(reason);
    sql("UPDATE ci_scaleset_proofs
         SET phase = ?2, hub_cleanup_verified = ?3, agent_cleanup_verified = ?4,
             quarantine_reason = ?5, updated_at = ?6
         WHERE operation_id = ?1")?
    .bind(operation_id.to_string())
    .bind(Phase::Quarantined.as_str())
    .bind(i64::from(hub_cleanup_verified))
    .bind(i64::from(agent_cleanup_verified))
    .bind(&reason)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// One non-cleaned Scale Set proof as `ci:inventory` lists it: ownership, phase and quarantine
/// only. It never reads the session, order, request or container columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofSummary {
    pub operation_id: Uuid,
    pub node: String,
    pub organization: String,
    pub repository: String,
    pub repository_id: i64,
    pub scale_set_name: String,
    pub runner_name: Option<String>,
    /// The job name the proof was admitted for, from its Operation's parameters.
    pub job_name: Option<String>,
    pub phase: Phase,
    pub quarantine_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Every Scale Set proof that is not `cleaned` (in progress or quarantined), most recently
/// updated first.
pub async fn list_uncleaned() -> Result<Vec<ProofSummary>> {
    sql(
        "SELECT p.operation_id, COALESCE((SELECT name FROM node_names WHERE id = p.node), p.node), p.organization, p.repository, p.repository_id,
            p.scale_set_name, p.runner_name,
            CASE WHEN json_valid(o.params) AND json_type(o.params, '$.job_name') = 'text'
                 THEN json_extract(o.params, '$.job_name') END,
            p.phase, p.quarantine_reason, p.created_at, p.updated_at
         FROM ci_scaleset_proofs p
         LEFT JOIN operations o ON o.id = p.operation_id
         WHERE p.phase != 'cleaned'
         ORDER BY p.updated_at DESC, p.operation_id",
    )?
    .select()
    .await?
    .iter()
    .map(|r| {
        let op_raw: String = r.try_get(0)?;
        let phase_raw: String = r.try_get(8)?;
        Ok(ProofSummary {
            operation_id: op_raw.parse().map_err(|err| {
                laravel::Error::msg(format!("invalid operation_id {op_raw:?}: {err}"))
            })?,
            node: r.try_get(1)?,
            organization: r.try_get(2)?,
            repository: r.try_get(3)?,
            repository_id: r.try_get(4)?,
            scale_set_name: r.try_get(5)?,
            runner_name: r.try_get(6)?,
            job_name: r.try_get(7)?,
            phase: Phase::parse(&phase_raw).ok_or_else(|| {
                laravel::Error::msg(format!("unknown scaleset phase {phase_raw:?}"))
            })?,
            quarantine_reason: r.try_get(9)?,
            created_at: time(r, 10)?,
            updated_at: time(r, 11)?,
        })
    })
    .collect()
}
