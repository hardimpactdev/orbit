//! Durable, strictly non-secret ownership, host-wide 2-slot reservation, per-label exclusivity,
//! and quarantine records for opt-in private native macOS GitHub Actions Scale Set workloads
//! (`ci.scaleset_macos_native`).

use chrono::{DateTime, Utc};
use laravel::db::Row;
use uuid::Uuid;

use super::{Result, sql, time, ts};
use crate::scaleset_macos::MACOS_NATIVE_HOST_SLOT_COUNT;

/// Durable lifecycle phase of one Hub-owned single-job repository Scale Set incarnation for
/// `macos_native`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetPhase {
    CreatingScaleSet,
    ScaleSetCreated,
    CreatingSession,
    Active,
    TearingDown,
    Cleaned,
    Quarantined,
}

impl SetPhase {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CreatingScaleSet => "creating_scale_set",
            Self::ScaleSetCreated => "scale_set_created",
            Self::CreatingSession => "creating_session",
            Self::Active => "active",
            Self::TearingDown => "tearing_down",
            Self::Cleaned => "cleaned",
            Self::Quarantined => "quarantined",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "creating_scale_set" => Self::CreatingScaleSet,
            "scale_set_created" => Self::ScaleSetCreated,
            "creating_session" => Self::CreatingSession,
            "active" => Self::Active,
            "tearing_down" => Self::TearingDown,
            "cleaned" => Self::Cleaned,
            "quarantined" => Self::Quarantined,
            _ => return None,
        })
    }
}

/// Durable lifecycle phase of one native macOS Scale Set assignment Operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignmentPhase {
    WaitingSlot,
    SlotClaimed,
    AcquiringJob,
    GeneratingJit,
    DispatchingOrder,
    WaitingCompletion,
    TearingDown,
    Cleaned,
    Quarantined,
}

impl AssignmentPhase {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WaitingSlot => "waiting_slot",
            Self::SlotClaimed => "slot_claimed",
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
            "waiting_slot" => Self::WaitingSlot,
            "slot_claimed" => Self::SlotClaimed,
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

/// Strictly non-secret durable Scale Set ownership record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetRecord {
    pub id: Uuid,
    pub node: String,
    pub organization: String,
    pub organization_id: i64,
    pub installation_id: i64,
    pub repository: String,
    pub repository_id: i64,
    pub scale_set_name: String,
    pub runner_group_id: i64,
    pub owner_name: String,
    pub scale_set_id: Option<i64>,
    pub session_id: Option<String>,
    pub phase: SetPhase,
    pub quarantine_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Strictly non-secret initial Scale Set record inserted BEFORE `create_scale_set`.
#[derive(Debug, Clone)]
pub struct NewSetRecord<'a> {
    pub id: Uuid,
    pub node: &'a str,
    pub organization: &'a str,
    pub organization_id: i64,
    pub installation_id: i64,
    pub repository: &'a str,
    pub repository_id: i64,
    pub scale_set_name: &'a str,
    pub runner_group_id: i64,
    pub owner_name: &'a str,
}

/// Strictly non-secret durable per-assignment ownership, slot claim, and quarantine record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssignmentRecord {
    pub operation_id: Uuid,
    pub run_id: String,
    pub node: String,
    pub host_slot: Option<u8>,
    pub set_record_id: Option<Uuid>,
    pub organization: String,
    pub organization_id: i64,
    pub installation_id: i64,
    pub repository: String,
    pub repository_id: i64,
    pub scale_set_name: String,
    pub runner_group_id: i64,
    pub workflow_path: String,
    pub git_ref: String,
    pub head_sha: String,
    pub workflow_run_id: i64,
    pub run_attempt: u32,
    pub job_name: String,
    pub job_id: i64,
    pub scale_set_id: Option<i64>,
    pub runner_request_id: Option<i64>,
    pub queue_job_id: Option<String>,
    pub runner_name: Option<String>,
    pub runner_id: Option<i64>,
    pub order_id: Option<String>,
    pub agent_slot: Option<String>,
    pub phase: AssignmentPhase,
    pub hub_cleanup_verified: bool,
    pub agent_cleanup_verified: bool,
    pub quarantine_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Strictly non-secret initial assignment record inserted atomically with the Operation.
#[derive(Debug, Clone)]
pub struct NewAssignmentRecord<'a> {
    pub operation_id: Uuid,
    pub run_id: &'a str,
    pub node: &'a str,
    pub host_slot: Option<u8>,
    pub organization: &'a str,
    pub organization_id: i64,
    pub installation_id: i64,
    pub repository: &'a str,
    pub repository_id: i64,
    pub scale_set_name: &'a str,
    pub runner_group_id: i64,
    pub workflow_path: &'a str,
    pub git_ref: &'a str,
    pub head_sha: &'a str,
    pub workflow_run_id: i64,
    pub run_attempt: u32,
    pub job_name: &'a str,
    pub job_id: i64,
}

/// Point-in-time host slot occupancy across `slot-0` and `slot-1` on `node`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostSlotOccupancy {
    pub free_slot: Option<u8>,
    pub active_slots: usize,
    pub quarantined_slots: usize,
}

// An order goes to the node by its name. One that is gone keeps its identity until the record is cleaned, so what it has
// to clean up is never asked of a node that took its name.
macro_rules! set_columns {
    () => {
        "id, COALESCE((SELECT name FROM nodes WHERE id = node), \
         CASE phase WHEN 'cleaned' THEN (SELECT name FROM node_names WHERE id = node) END, node), organization, organization_id, installation_id, repository, repository_id, \
         scale_set_name, runner_group_id, owner_name, scale_set_id, session_id, phase, \
         quarantine_reason, created_at, updated_at"
    };
}

macro_rules! assignment_columns {
    () => {
        "operation_id, run_id, COALESCE((SELECT name FROM nodes WHERE id = node), \
         CASE phase WHEN 'cleaned' THEN (SELECT name FROM node_names WHERE id = node) END, node), host_slot, set_record_id, organization, organization_id, \
         installation_id, repository, repository_id, scale_set_name, runner_group_id, \
         workflow_path, git_ref, head_sha, workflow_run_id, run_attempt, job_name, job_id, \
         scale_set_id, runner_request_id, queue_job_id, runner_name, runner_id, order_id, \
         agent_slot, phase, hub_cleanup_verified, agent_cleanup_verified, \
         quarantine_reason, created_at, updated_at"
    };
}

fn decode_set(r: &Row) -> Result<SetRecord> {
    let id_raw: String = r.try_get(0)?;
    let id = id_raw
        .parse()
        .map_err(|err| laravel::Error::msg(format!("invalid set id {id_raw:?}: {err}")))?;
    let phase_raw: String = r.try_get(12)?;
    let phase = SetPhase::parse(&phase_raw).ok_or_else(|| {
        laravel::Error::msg(format!("unknown macos scaleset phase {phase_raw:?}"))
    })?;
    Ok(SetRecord {
        id,
        node: r.try_get(1)?,
        organization: r.try_get(2)?,
        organization_id: r.try_get(3)?,
        installation_id: r.try_get(4)?,
        repository: r.try_get(5)?,
        repository_id: r.try_get(6)?,
        scale_set_name: r.try_get(7)?,
        runner_group_id: r.try_get(8)?,
        owner_name: r.try_get(9)?,
        scale_set_id: r.try_get(10)?,
        session_id: r.try_get(11)?,
        phase,
        quarantine_reason: r.try_get(13)?,
        created_at: time(r, 14)?,
        updated_at: time(r, 15)?,
    })
}

fn decode_assignment(r: &Row) -> Result<AssignmentRecord> {
    let op_raw: String = r.try_get(0)?;
    let operation_id = op_raw
        .parse()
        .map_err(|err| laravel::Error::msg(format!("invalid operation_id {op_raw:?}: {err}")))?;
    let host_slot_raw: Option<i64> = r.try_get(3)?;
    let host_slot = match host_slot_raw {
        None => None,
        Some(0) => Some(0),
        Some(1) => Some(1),
        Some(other) => {
            return Err(laravel::Error::msg(format!(
                "invalid host_slot {other} in ci_scaleset_macos_assignments"
            )));
        }
    };
    let set_id_raw: Option<String> = r.try_get(4)?;
    let set_record_id =
        match set_id_raw {
            None => None,
            Some(raw) => Some(raw.parse().map_err(|err| {
                laravel::Error::msg(format!("invalid set_record_id {raw:?}: {err}"))
            })?),
        };
    let run_attempt_raw: i64 = r.try_get(16)?;
    let run_attempt = u32::try_from(run_attempt_raw).map_err(|_| {
        laravel::Error::msg(format!(
            "invalid run_attempt {run_attempt_raw} in ci_scaleset_macos_assignments"
        ))
    })?;
    let phase_raw: String = r.try_get(26)?;
    let phase = AssignmentPhase::parse(&phase_raw).ok_or_else(|| {
        laravel::Error::msg(format!("unknown macos assignment phase {phase_raw:?}"))
    })?;
    Ok(AssignmentRecord {
        operation_id,
        run_id: r.try_get(1)?,
        node: r.try_get(2)?,
        host_slot,
        set_record_id,
        organization: r.try_get(5)?,
        organization_id: r.try_get(6)?,
        installation_id: r.try_get(7)?,
        repository: r.try_get(8)?,
        repository_id: r.try_get(9)?,
        scale_set_name: r.try_get(10)?,
        runner_group_id: r.try_get(11)?,
        workflow_path: r.try_get(12)?,
        git_ref: r.try_get(13)?,
        head_sha: r.try_get(14)?,
        workflow_run_id: r.try_get(15)?,
        run_attempt,
        job_name: r.try_get(17)?,
        job_id: r.try_get(18)?,
        scale_set_id: r.try_get(19)?,
        runner_request_id: r.try_get(20)?,
        queue_job_id: r.try_get(21)?,
        runner_name: r.try_get(22)?,
        runner_id: r.try_get(23)?,
        order_id: r.try_get(24)?,
        agent_slot: r.try_get(25)?,
        phase,
        hub_cleanup_verified: r.try_get::<i64>(27)? != 0,
        agent_cleanup_verified: r.try_get::<i64>(28)? != 0,
        quarantine_reason: r.try_get(29)?,
        created_at: time(r, 30)?,
        updated_at: time(r, 31)?,
    })
}

/// Inspects current host-wide slot occupancy (`0..MACOS_NATIVE_HOST_SLOT_COUNT`) on `node`.
pub async fn host_slot_occupancy(node: &str) -> Result<HostSlotOccupancy> {
    let rows = sql("SELECT host_slot, phase FROM ci_scaleset_macos_assignments
         WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND host_slot IS NOT NULL AND phase != 'cleaned'")?
    .bind(node)
    .select()
    .await?;

    let mut occupied = [false; MACOS_NATIVE_HOST_SLOT_COUNT];
    let mut active_slots = 0usize;
    let mut quarantined_slots = 0usize;
    for row in rows {
        let slot: i64 = row.try_get(0)?;
        let phase: String = row.try_get(1)?;
        if let Ok(idx) = usize::try_from(slot)
            && idx < MACOS_NATIVE_HOST_SLOT_COUNT
        {
            occupied[idx] = true;
        }
        if phase == AssignmentPhase::Quarantined.as_str() {
            quarantined_slots += 1;
        } else {
            active_slots += 1;
        }
    }
    let free_slot = occupied
        .iter()
        .position(|used| !used)
        .and_then(|idx| u8::try_from(idx).ok());
    Ok(HostSlotOccupancy {
        free_slot,
        active_slots,
        quarantined_slots,
    })
}

/// Returns the non-cleaned Scale Set record for `scale_set_name`, if any.
pub async fn active_or_quarantined_set_by_label(scale_set_name: &str) -> Result<Option<SetRecord>> {
    sql(concat!(
        "SELECT ",
        set_columns!(),
        " FROM ci_scaleset_macos_sets
          WHERE scale_set_name = ?1 AND phase != 'cleaned'
          LIMIT 1"
    ))?
    .bind(scale_set_name)
    .select_one()
    .await?
    .as_ref()
    .map(decode_set)
    .transpose()
}

/// Returns a Scale Set record by its primary UUID.
pub async fn get_set(id: Uuid) -> Result<Option<SetRecord>> {
    sql(concat!(
        "SELECT ",
        set_columns!(),
        " FROM ci_scaleset_macos_sets WHERE id = ?1"
    ))?
    .bind(id.to_string())
    .select_one()
    .await?
    .as_ref()
    .map(decode_set)
    .transpose()
}

/// Lists all quarantined Scale Set incarnations on `node` (oldest first).
pub async fn list_quarantined_sets(node: &str) -> Result<Vec<SetRecord>> {
    let rows = sql(concat!(
        "SELECT ",
        set_columns!(),
        " FROM ci_scaleset_macos_sets
          WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND phase = 'quarantined'
          ORDER BY created_at ASC, rowid ASC"
    ))?
    .bind(node)
    .select()
    .await?;
    rows.iter().map(decode_set).collect()
}

/// Inserts a new `creating_scale_set` record BEFORE calling `POST /runnerscalesets`.
pub async fn insert_set(rec: &NewSetRecord<'_>, now: DateTime<Utc>) -> Result<()> {
    let now = ts(now);
    sql("INSERT INTO ci_scaleset_macos_sets (
            id, node, organization, organization_id, installation_id, repository, repository_id,
            scale_set_name, runner_group_id, owner_name, phase, created_at, updated_at
        ) VALUES (?1, (SELECT id FROM nodes WHERE name = ?2), ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)")?
    .bind(rec.id.to_string())
    .bind(rec.node)
    .bind(rec.organization)
    .bind(rec.organization_id)
    .bind(rec.installation_id)
    .bind(rec.repository)
    .bind(rec.repository_id)
    .bind(rec.scale_set_name)
    .bind(rec.runner_group_id)
    .bind(rec.owner_name)
    .bind(SetPhase::CreatingScaleSet.as_str())
    .bind(&now)
    .insert()
    .await?;
    Ok(())
}

/// Persists the returned Scale Set ID immediately after `create_scale_set` succeeds.
pub async fn record_set_scale_set_id(
    id: Uuid,
    scale_set_id: i64,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE ci_scaleset_macos_sets
         SET scale_set_id = ?2, phase = ?3, updated_at = ?4
         WHERE id = ?1")?
    .bind(id.to_string())
    .bind(scale_set_id)
    .bind(SetPhase::ScaleSetCreated.as_str())
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Persists a Scale Set phase transition.
pub async fn set_set_phase(id: Uuid, phase: SetPhase, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE ci_scaleset_macos_sets SET phase = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(id.to_string())
        .bind(phase.as_str())
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

/// Persists the returned session ID immediately after `create_session` succeeds.
pub async fn record_set_session_id(id: Uuid, session_id: &str, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE ci_scaleset_macos_sets
         SET session_id = ?2, phase = ?3, updated_at = ?4
         WHERE id = ?1")?
    .bind(id.to_string())
    .bind(session_id)
    .bind(SetPhase::Active.as_str())
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Marks a Scale Set incarnation cleaned after verified absence.
pub async fn mark_set_cleaned(id: Uuid, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE ci_scaleset_macos_sets
         SET phase = ?2, quarantine_reason = NULL, updated_at = ?3
         WHERE id = ?1")?
    .bind(id.to_string())
    .bind(SetPhase::Cleaned.as_str())
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Quarantines a Scale Set incarnation whose teardown or ownership verification failed.
pub async fn mark_set_quarantined(id: Uuid, reason: &str, now: DateTime<Utc>) -> Result<()> {
    let reason = orbit_redact::redact_credentials(reason);
    sql("UPDATE ci_scaleset_macos_sets
         SET phase = ?2, quarantine_reason = ?3, updated_at = ?4
         WHERE id = ?1")?
    .bind(id.to_string())
    .bind(SetPhase::Quarantined.as_str())
    .bind(&reason)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Checks whether a non-cleaned assignment already owns `scale_set_name`.
pub async fn find_active_or_quarantined_by_label(
    scale_set_name: &str,
) -> Result<Option<AssignmentRecord>> {
    sql(concat!(
        "SELECT ",
        assignment_columns!(),
        " FROM ci_scaleset_macos_assignments
          WHERE scale_set_name = ?1 AND phase != 'cleaned'
          LIMIT 1"
    ))?
    .bind(scale_set_name)
    .select_one()
    .await?
    .as_ref()
    .map(decode_assignment)
    .transpose()
}

/// Checks whether a non-cleaned assignment already exists for the exact job ID or job name in the
/// same repository run attempt.
pub async fn find_duplicate_active_job(
    repository_id: i64,
    workflow_run_id: i64,
    run_attempt: u32,
    job_id: i64,
    job_name: &str,
) -> Result<Option<AssignmentRecord>> {
    sql(concat!(
        "SELECT ",
        assignment_columns!(),
        " FROM ci_scaleset_macos_assignments
          WHERE repository_id = ?1
            AND workflow_run_id = ?2
            AND run_attempt = ?3
            AND (job_id = ?4 OR job_name = ?5)
            AND phase != 'cleaned'
          LIMIT 1"
    ))?
    .bind(repository_id)
    .bind(workflow_run_id)
    .bind(i64::from(run_attempt))
    .bind(job_id)
    .bind(job_name)
    .select_one()
    .await?
    .as_ref()
    .map(decode_assignment)
    .transpose()
}

/// Lists all quarantined assignments on `node` (oldest first).
pub async fn list_quarantined_assignments(node: &str) -> Result<Vec<AssignmentRecord>> {
    let rows = sql(concat!(
        "SELECT ",
        assignment_columns!(),
        " FROM ci_scaleset_macos_assignments
          WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND phase = 'quarantined'
          ORDER BY created_at ASC, rowid ASC"
    ))?
    .bind(node)
    .select()
    .await?;
    rows.iter().map(decode_assignment).collect()
}

/// Returns the durable assignment record for `operation_id`.
pub async fn get_assignment(operation_id: Uuid) -> Result<Option<AssignmentRecord>> {
    sql(concat!(
        "SELECT ",
        assignment_columns!(),
        " FROM ci_scaleset_macos_assignments WHERE operation_id = ?1"
    ))?
    .bind(operation_id.to_string())
    .select_one()
    .await?
    .as_ref()
    .map(decode_assignment)
    .transpose()
}

/// Inserts a new assignment record atomically with its Operation.
pub async fn insert_assignment(rec: &NewAssignmentRecord<'_>, now: DateTime<Utc>) -> Result<()> {
    let now = ts(now);
    let phase = if rec.host_slot.is_some() {
        AssignmentPhase::SlotClaimed
    } else {
        AssignmentPhase::WaitingSlot
    };
    sql("INSERT INTO ci_scaleset_macos_assignments (
            operation_id, run_id, node, host_slot, organization, organization_id, installation_id,
            repository, repository_id, scale_set_name, runner_group_id, workflow_path, git_ref,
            head_sha, workflow_run_id, run_attempt, job_name, job_id, phase,
            hub_cleanup_verified, agent_cleanup_verified, created_at, updated_at
        ) VALUES (
            ?1, ?2, (SELECT id FROM nodes WHERE name = ?3), ?4, ?5, ?6, ?7,
            ?8, ?9, ?10, ?11, ?12, ?13,
            ?14, ?15, ?16, ?17, ?18, ?19,
            0, 0, ?20, ?20
        )")?
    .bind(rec.operation_id.to_string())
    .bind(rec.run_id)
    .bind(rec.node)
    .bind(rec.host_slot.map(i64::from))
    .bind(rec.organization)
    .bind(rec.organization_id)
    .bind(rec.installation_id)
    .bind(rec.repository)
    .bind(rec.repository_id)
    .bind(rec.scale_set_name)
    .bind(rec.runner_group_id)
    .bind(rec.workflow_path)
    .bind(rec.git_ref)
    .bind(rec.head_sha)
    .bind(rec.workflow_run_id)
    .bind(i64::from(rec.run_attempt))
    .bind(rec.job_name)
    .bind(rec.job_id)
    .bind(phase.as_str())
    .bind(&now)
    .insert()
    .await?;
    Ok(())
}

/// Outcome of attempting to atomically claim a verified free host slot for a waiting assignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotClaimOutcome {
    /// Claimed host slot `0` or `1` in SQLite.
    Claimed(u8),
    /// All slots are occupied, with at least one active job that can still finish and release.
    Wait,
    /// Both host slots are durably quarantined (no active job can free a slot).
    AllQuarantined,
}

/// Returns whether any assignment on `node` is currently waiting for a verified free host slot.
pub async fn has_waiting_assignments(node: &str) -> Result<bool> {
    let found = sql("SELECT 1 FROM ci_scaleset_macos_assignments
         WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND host_slot IS NULL AND phase = 'waiting_slot'
         LIMIT 1")?
    .bind(node)
    .select_one()
    .await?;
    Ok(found.is_some())
}

/// Atomically claims the lowest free verified host slot (`0` or `1`) for `operation_id` if one is
/// free and `operation_id` is the oldest waiting assignment on `node`.
pub async fn try_claim_host_slot(
    operation_id: Uuid,
    node: &str,
    now: DateTime<Utc>,
) -> Result<SlotClaimOutcome> {
    let occupancy = host_slot_occupancy(node).await?;
    if occupancy.quarantined_slots >= MACOS_NATIVE_HOST_SLOT_COUNT {
        return Ok(SlotClaimOutcome::AllQuarantined);
    }
    let Some(free_slot) = occupancy.free_slot else {
        return Ok(SlotClaimOutcome::Wait);
    };
    // Preserve strict host-wide FIFO fairness across waiting assignments.
    let next_waiter: Option<String> = sql("SELECT operation_id FROM ci_scaleset_macos_assignments
         WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND host_slot IS NULL AND phase = 'waiting_slot'
         ORDER BY created_at ASC, rowid ASC
         LIMIT 1")?
    .bind(node)
    .select_one()
    .await?
    .map(|row| row.try_get(0))
    .transpose()?;
    let op_str = operation_id.to_string();
    if next_waiter.as_deref() != Some(op_str.as_str()) {
        return Ok(SlotClaimOutcome::Wait);
    }
    let updated = sql("UPDATE ci_scaleset_macos_assignments
         SET host_slot = ?2, phase = ?3, updated_at = ?4
         WHERE operation_id = ?1 AND host_slot IS NULL AND phase = 'waiting_slot'")?
    .bind(&op_str)
    .bind(i64::from(free_slot))
    .bind(AssignmentPhase::SlotClaimed.as_str())
    .bind(ts(now))
    .update()
    .await?;
    if updated == 1 {
        Ok(SlotClaimOutcome::Claimed(free_slot))
    } else {
        Ok(SlotClaimOutcome::Wait)
    }
}

/// Links an assignment to its Hub-owned Scale Set incarnation BEFORE calling `create_scale_set`.
pub async fn bind_assignment_set_intent(
    operation_id: Uuid,
    set_record_id: Uuid,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE ci_scaleset_macos_assignments
         SET set_record_id = ?2, updated_at = ?3
         WHERE operation_id = ?1")?
    .bind(operation_id.to_string())
    .bind(set_record_id.to_string())
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Persists the numeric GitHub Scale Set ID on an assignment immediately after creation.
pub async fn bind_assignment_scale_set_id(
    operation_id: Uuid,
    scale_set_id: i64,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE ci_scaleset_macos_assignments
         SET scale_set_id = ?2, updated_at = ?3
         WHERE operation_id = ?1")?
    .bind(operation_id.to_string())
    .bind(scale_set_id)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Persists the correlated positive `runner_request_id` (and optional `queue_job_id`) BEFORE
/// calling `acquirejobs`.
pub async fn record_acquiring_job(
    operation_id: Uuid,
    runner_request_id: i64,
    queue_job_id: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE ci_scaleset_macos_assignments
         SET runner_request_id = ?2, queue_job_id = ?3, phase = ?4, updated_at = ?5
         WHERE operation_id = ?1")?
    .bind(operation_id.to_string())
    .bind(runner_request_id)
    .bind(queue_job_id)
    .bind(AssignmentPhase::AcquiringJob.as_str())
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Persists a direct `JobAssigned` identity (positive or `NULL` for direct `0 + UUID`) without
/// entering `AcquiringJob`.
pub async fn record_direct_assigned_job(
    operation_id: Uuid,
    runner_request_id: Option<i64>,
    queue_job_id: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE ci_scaleset_macos_assignments
         SET runner_request_id = ?2, queue_job_id = ?3, updated_at = ?4
         WHERE operation_id = ?1")?
    .bind(operation_id.to_string())
    .bind(runner_request_id)
    .bind(queue_job_id)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Persists deterministic `runner_name` BEFORE calling `generatejitconfig`.
pub async fn record_generating_jit(
    operation_id: Uuid,
    runner_name: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE ci_scaleset_macos_assignments
         SET runner_name = ?2, phase = ?3, updated_at = ?4
         WHERE operation_id = ?1")?
    .bind(operation_id.to_string())
    .bind(runner_name)
    .bind(AssignmentPhase::GeneratingJit.as_str())
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Persists returned `runner_id` and deterministic `order_id` BEFORE calling `send_order_receipt`.
pub async fn record_dispatching_order(
    operation_id: Uuid,
    runner_id: i64,
    order_id: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE ci_scaleset_macos_assignments
         SET runner_id = ?2, order_id = ?3, phase = ?4, updated_at = ?5
         WHERE operation_id = ?1")?
    .bind(operation_id.to_string())
    .bind(runner_id)
    .bind(order_id)
    .bind(AssignmentPhase::DispatchingOrder.as_str())
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Records that Orbit Agent slot cleanup has been verified (and optional Orbit Agent slot label).
pub async fn mark_agent_cleanup_verified(
    operation_id: Uuid,
    agent_slot: Option<&str>,
    next_phase: Option<AssignmentPhase>,
    now: DateTime<Utc>,
) -> Result<()> {
    let op_id = operation_id.to_string();
    let now = ts(now);
    match (agent_slot, next_phase) {
        (Some(slot), Some(phase)) => {
            sql("UPDATE ci_scaleset_macos_assignments
                 SET agent_cleanup_verified = 1, agent_slot = ?2, phase = ?3, updated_at = ?4
                 WHERE operation_id = ?1")?
            .bind(&op_id)
            .bind(slot)
            .bind(phase.as_str())
            .bind(&now)
            .update()
            .await?;
        }
        (Some(slot), None) => {
            sql("UPDATE ci_scaleset_macos_assignments
                 SET agent_cleanup_verified = 1, agent_slot = ?2, updated_at = ?3
                 WHERE operation_id = ?1")?
            .bind(&op_id)
            .bind(slot)
            .bind(&now)
            .update()
            .await?;
        }
        (None, Some(phase)) => {
            sql("UPDATE ci_scaleset_macos_assignments
                 SET agent_cleanup_verified = 1, phase = ?2, updated_at = ?3
                 WHERE operation_id = ?1")?
            .bind(&op_id)
            .bind(phase.as_str())
            .bind(&now)
            .update()
            .await?;
        }
        (None, None) => {
            sql("UPDATE ci_scaleset_macos_assignments
                 SET agent_cleanup_verified = 1, updated_at = ?2
                 WHERE operation_id = ?1")?
            .bind(&op_id)
            .bind(&now)
            .update()
            .await?;
        }
    }
    Ok(())
}

/// Persists an assignment phase transition.
pub async fn set_assignment_phase(
    operation_id: Uuid,
    phase: AssignmentPhase,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE ci_scaleset_macos_assignments SET phase = ?2, updated_at = ?3 WHERE operation_id = ?1")?
        .bind(operation_id.to_string())
        .bind(phase.as_str())
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

/// Marks the assignment cleaned on BOTH Hub and Orbit Agent, releasing its `host_slot` and label.
pub async fn mark_assignment_cleaned(operation_id: Uuid, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE ci_scaleset_macos_assignments
         SET phase = ?2, hub_cleanup_verified = 1, agent_cleanup_verified = 1,
             quarantine_reason = NULL, updated_at = ?3
         WHERE operation_id = ?1")?
    .bind(operation_id.to_string())
    .bind(AssignmentPhase::Cleaned.as_str())
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Quarantines an assignment whose outcome or cleanup verification is ambiguous or failed, keeping
/// its `host_slot` and label blocked across restarts.
pub async fn mark_assignment_quarantined(
    operation_id: Uuid,
    hub_cleanup_verified: bool,
    agent_cleanup_verified: bool,
    reason: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let reason = orbit_redact::redact_credentials(reason);
    sql("UPDATE ci_scaleset_macos_assignments
         SET phase = ?2, hub_cleanup_verified = ?3, agent_cleanup_verified = ?4,
             quarantine_reason = ?5, updated_at = ?6
         WHERE operation_id = ?1")?
    .bind(operation_id.to_string())
    .bind(AssignmentPhase::Quarantined.as_str())
    .bind(i64::from(hub_cleanup_verified))
    .bind(i64::from(agent_cleanup_verified))
    .bind(&reason)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Counts ALL other non-cleaned assignments (excluding `operation_id`, INCLUDING quarantined)
/// referencing `set_record_id`. Callers MUST fail closed on `Err` and never tear down a Scale Set
/// when this count is non-zero or unreadable.
pub async fn count_other_non_cleaned_assignments_for_set(
    set_record_id: Uuid,
    exclude_operation_id: Uuid,
) -> Result<i64> {
    let row = sql("SELECT COUNT(*) FROM ci_scaleset_macos_assignments
         WHERE set_record_id = ?1
           AND operation_id != ?2
           AND phase != 'cleaned'")?
    .bind(set_record_id.to_string())
    .bind(exclude_operation_id.to_string())
    .select_one()
    .await?;
    match row {
        Some(r) => Ok(r.try_get(0)?),
        None => Ok(0),
    }
}

/// Counts ALL non-cleaned assignments referencing `set_record_id`.
pub async fn count_non_cleaned_assignments_for_set(set_record_id: Uuid) -> Result<i64> {
    let row = sql("SELECT COUNT(*) FROM ci_scaleset_macos_assignments
         WHERE set_record_id = ?1 AND phase != 'cleaned'")?
    .bind(set_record_id.to_string())
    .select_one()
    .await?;
    match row {
        Some(r) => Ok(r.try_get(0)?),
        None => Ok(0),
    }
}

/// One non-cleaned native macOS Scale Set as `ci:inventory` lists it. It never reads the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetSummary {
    pub id: Uuid,
    pub node: String,
    pub organization: String,
    pub repository: String,
    pub repository_id: i64,
    pub scale_set_name: String,
    pub scale_set_id: Option<i64>,
    pub phase: SetPhase,
    pub quarantine_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One non-cleaned native macOS assignment as `ci:inventory` lists it. It never reads the order,
/// queue job, request or Orbit Agent slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssignmentSummary {
    pub operation_id: Uuid,
    pub node: String,
    pub host_slot: Option<u8>,
    pub organization: String,
    pub repository: String,
    pub repository_id: i64,
    pub scale_set_name: String,
    pub runner_name: Option<String>,
    pub job_name: String,
    pub job_id: i64,
    pub phase: AssignmentPhase,
    pub quarantine_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Every native macOS Scale Set that is not `cleaned`, most recently updated first.
pub async fn list_uncleaned_sets() -> Result<Vec<SetSummary>> {
    sql(
        "SELECT id, COALESCE((SELECT name FROM node_names WHERE id = node), node), organization, repository, repository_id, scale_set_name, scale_set_id,
            phase, quarantine_reason, created_at, updated_at
         FROM ci_scaleset_macos_sets
         WHERE phase != 'cleaned'
         ORDER BY updated_at DESC, id",
    )?
    .select()
    .await?
    .iter()
    .map(|r| {
        let id_raw: String = r.try_get(0)?;
        let phase_raw: String = r.try_get(7)?;
        Ok(SetSummary {
            id: id_raw
                .parse()
                .map_err(|err| laravel::Error::msg(format!("invalid set id {id_raw:?}: {err}")))?,
            node: r.try_get(1)?,
            organization: r.try_get(2)?,
            repository: r.try_get(3)?,
            repository_id: r.try_get(4)?,
            scale_set_name: r.try_get(5)?,
            scale_set_id: r.try_get(6)?,
            phase: SetPhase::parse(&phase_raw).ok_or_else(|| {
                laravel::Error::msg(format!("unknown macos scaleset phase {phase_raw:?}"))
            })?,
            quarantine_reason: r.try_get(8)?,
            created_at: time(r, 9)?,
            updated_at: time(r, 10)?,
        })
    })
    .collect()
}

/// Every native macOS assignment that is not `cleaned`, most recently updated first.
pub async fn list_uncleaned_assignments() -> Result<Vec<AssignmentSummary>> {
    sql(
        "SELECT operation_id, COALESCE((SELECT name FROM node_names WHERE id = node), node), host_slot, organization, repository, repository_id,
            scale_set_name, runner_name, job_name, job_id, phase, quarantine_reason, created_at,
            updated_at
         FROM ci_scaleset_macos_assignments
         WHERE phase != 'cleaned'
         ORDER BY updated_at DESC, operation_id",
    )?
    .select()
    .await?
    .iter()
    .map(|r| {
        let op_raw: String = r.try_get(0)?;
        let host_slot: Option<i64> = r.try_get(2)?;
        let phase_raw: String = r.try_get(10)?;
        Ok(AssignmentSummary {
            operation_id: op_raw.parse().map_err(|err| {
                laravel::Error::msg(format!("invalid operation_id {op_raw:?}: {err}"))
            })?,
            node: r.try_get(1)?,
            host_slot: host_slot
                .map(|slot| {
                    u8::try_from(slot).map_err(|_| {
                        laravel::Error::msg(format!(
                            "invalid host_slot {slot} in ci_scaleset_macos_assignments"
                        ))
                    })
                })
                .transpose()?,
            organization: r.try_get(3)?,
            repository: r.try_get(4)?,
            repository_id: r.try_get(5)?,
            scale_set_name: r.try_get(6)?,
            runner_name: r.try_get(7)?,
            job_name: r.try_get(8)?,
            job_id: r.try_get(9)?,
            phase: AssignmentPhase::parse(&phase_raw).ok_or_else(|| {
                laravel::Error::msg(format!("unknown macos assignment phase {phase_raw:?}"))
            })?,
            quarantine_reason: r.try_get(11)?,
            created_at: time(r, 12)?,
            updated_at: time(r, 13)?,
        })
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::ensure_node;

    /// What a node that is gone has to clean up is no node's that takes its name. Once it is over, people read the name.
    #[laravel::test(app = crate::testing::testing)]
    async fn an_uncleaned_set_is_no_other_node_s_that_takes_the_name() {
        ensure_node("nick").await;
        let node = crate::db::node_ids::require("nick").await.unwrap();
        let id = Uuid::new_v4();
        insert_set(
            &NewSetRecord {
                id,
                node: "nick",
                organization: "acme",
                organization_id: 1,
                installation_id: 1,
                repository: "acme/shop",
                repository_id: 1,
                scale_set_name: "set",
                runner_group_id: 1,
                owner_name: "set",
            },
            Utc::now(),
        )
        .await
        .unwrap();
        let named = async || get_set(id).await.unwrap().unwrap().node;
        assert_eq!(named().await, "nick");
        sql("DELETE FROM nodes WHERE name = 'nick'")
            .unwrap()
            .delete()
            .await
            .unwrap();
        ensure_node("nick").await;
        assert_eq!(named().await, node.to_string());
        set_set_phase(id, SetPhase::Cleaned, Utc::now())
            .await
            .unwrap();
        assert_eq!(named().await, "nick");
    }
}
