//! What a caller changed in the course a manual task would have taken on autopilot (`task_interventions`). `task:show`
//! lists them and the task insights count them per Project, so a Project's readiness for autopilot can be measured.
//!
//! A step that only does what autopilot would do next, without guidance or a reason, is no intervention.

use chrono::Utc;
use orbit_extension::HostResult;
use orbit_proto::instance_check::Commit;
use serde_json::{Value, json};

use crate::{
    model::GateKind,
    store::{self, sql},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// The caller steered an implementer turn.
    Guidance,
    /// The caller asked for another implementer turn where autopilot would have gone on.
    ExtraTurn,
    /// The caller gave a reason for a step autopilot would have taken too.
    StepOverride,
    /// The caller published a commit over the reviewer's open findings.
    ReviewOverride,
    ObjectiveEdit,
    BriefEdit,
    ManualPark,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Guidance => "guidance",
            Self::ExtraTurn => "extra_turn",
            Self::StepOverride => "step_override",
            Self::ReviewOverride => "review_override",
            Self::ObjectiveEdit => "objective_edit",
            Self::BriefEdit => "brief_edit",
            Self::ManualPark => "manual_park",
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Subject<'a> {
    pub gate: Option<GateKind>,
    pub reason: Option<&'a str>,
    pub commit: Option<&'a Commit>,
    /// The review handoff a [`Kind::ReviewOverride`] overrides.
    pub handoff: Option<i64>,
    /// The digest of the objectives a [`Kind::ReviewOverride`] was given for.
    pub objectives: Option<&'a str>,
}

/// Records one intervention in the caller's transaction.
pub(crate) async fn record(task: i64, kind: Kind, subject: Subject<'_>) -> HostResult<()> {
    sql(
        "INSERT INTO task_interventions (task_id, kind, gate, reason, commit_sha, handoff_id, created_at,
             objectives_sha256)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?
    .bind(task)
    .bind(kind.as_str())
    .bind(subject.gate.map(GateKind::as_str))
    .bind(subject.reason.map(orbit_redact::redact_credentials))
    .bind(subject.commit.map(Commit::as_str))
    .bind(subject.handoff)
    .bind(store::ts(Utc::now()))
    .bind(subject.objectives)
    .statement()
    .await
    .map_err(store::Error::from)?;
    Ok(())
}

/// The task's interventions as `task:show` lists them, oldest first.
pub(crate) async fn view(task: i64) -> HostResult<Value> {
    let rows = sql(
        "SELECT kind, gate, reason, commit_sha, created_at FROM task_interventions WHERE task_id = ?1 ORDER BY id",
    )?
    .bind(task)
    .select()
    .await
    .map_err(store::Error::from)?;
    let mut shown = Vec::with_capacity(rows.len());
    for r in &rows {
        let at: String = r.try_get(4).map_err(store::Error::from)?;
        shown.push(json!({
            "kind": r.try_get::<String>(0).map_err(store::Error::from)?,
            "gate": r.try_get::<Option<String>>(1).map_err(store::Error::from)?,
            "reason": r.try_get::<Option<String>>(2).map_err(store::Error::from)?,
            "commit": r.try_get::<Option<String>>(3).map_err(store::Error::from)?,
            "at": store::parse_time(&at)?,
        }));
    }
    Ok(Value::Array(shown))
}

/// Whether the caller published `commit` over the findings of its latest review, for the objectives with digest
/// `objectives`. A later review of the commit is not covered, nor are other objectives.
pub(crate) async fn overrides_review(
    task: i64,
    commit: &Commit,
    objectives: &str,
) -> HostResult<bool> {
    Ok(sql(
        "SELECT EXISTS (SELECT 1 FROM task_interventions v
             WHERE v.task_id = ?1 AND v.kind = 'review_override' AND v.commit_sha = ?2
               AND v.objectives_sha256 = ?3
               AND v.handoff_id = (SELECT max(h.id) FROM task_handoffs h
                                   WHERE h.task_id = ?1 AND h.kind = 'review' AND h.commit_sha = ?2))",
    )?
    .bind(task)
    .bind(commit.as_str())
    .bind(objectives)
    .scalar::<bool>()
    .await
    .map_err(store::Error::from)?
    .unwrap_or(false))
}
