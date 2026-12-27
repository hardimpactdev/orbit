//! The recorded evidence of a task as `GET /api/v1/tasks/{task}` shows it: the Hub's own checks, the delivery
//! and review receipts, the findings reviewers raised, and the agents' conversations with their summed usage.
//!
//! A read is strictly passive. It reads stored records only, so a completed, cancelled or torn-down task answers the
//! same evidence it recorded, without a Conn Server session, a wake, a metrics pull or a workflow step.

pub(crate) mod delivery;
pub(crate) mod history;
pub(crate) mod preview;

use orbit_extension::HostResult;
use serde_json::{Value, json};

use crate::{
    conversations::{self, UsageTotal},
    receipt::{Delivery, Review},
    store::sql,
    task_checks,
};

/// The evidence of task group `group`, or of its subtask `work` only. A subtask's evidence holds its own checks,
/// receipts and findings, and the conversations of its own `per_subtask` agents: a group-wide agent's usage is not
/// one subtask's.
pub(crate) async fn of(group: i64, work: Option<i64>) -> HostResult<Value> {
    let task = crate::tasks::find(group).await?;
    let mut deliveries = Vec::new();
    let mut reviews = Vec::new();
    let mut findings = Vec::new();
    for handoff in handoffs(group, work).await? {
        let subtask = (handoff.work != group).then_some(handoff.work);
        match handoff.kind.as_str() {
            "delivery" => {
                let Ok(receipt) = serde_json::from_str::<Delivery>(&handoff.receipt) else {
                    tracing::warn!(
                        handoff = handoff.id,
                        "Skipping an unreadable delivery receipt"
                    );
                    continue;
                };
                let receipt = serde_json::to_value(&receipt).unwrap_or_default();
                let mut delivery = json!({
                    "handoff_id": handoff.id,
                    "subtask_id": subtask,
                    "agent_id": handoff.agent,
                    "commit": handoff.commit,
                    // What the implementer reports it ran, not a check the Hub ran.
                    "reported_checks": receipt["check_results"],
                    "verification_summary": receipt["verification_summary"],
                    "created_at": handoff.created_at,
                });
                // This delivery's own result. The one whose check passed is the revision's `preview` stage too.
                if let Some(evidence) =
                    preview::of_delivery(&task, handoff.id, &handoff.commit).await?
                {
                    delivery["preview"] = json!(evidence.stage());
                }
                if let Some(reports) = receipt.get("objective_evidence") {
                    delivery["objective_evidence"] = reports.clone();
                }
                deliveries.push(delivery);
            }
            "review" => {
                let mut view: Value = serde_json::from_str(&handoff.receipt).unwrap_or_default();
                let receipt = serde_json::from_str::<Review>(&handoff.receipt).ok();
                if receipt.is_none() && view["verdict"] != "blocked" {
                    tracing::warn!(
                        handoff = handoff.id,
                        "Skipping an unreadable review receipt"
                    );
                    continue;
                }
                for finding in receipt.iter().flat_map(Review::findings) {
                    findings.push(json!({
                        "id": finding.id,
                        "resolution_condition": finding.resolution_condition,
                        "repair_regression": finding.repair_regression,
                        "handoff_id": handoff.id,
                        "subtask_id": subtask,
                        "commit": handoff.commit,
                        "category": finding.category.as_str(),
                        "description": finding.description,
                        "created_at": handoff.created_at,
                    }));
                }

                if let Some(fields) = view.as_object_mut() {
                    fields.remove("commit");
                    fields.insert("handoff_id".into(), json!(handoff.id));
                    fields.insert("subtask_id".into(), json!(subtask));
                    fields.insert("agent_id".into(), json!(handoff.agent));
                    fields.insert("commit".into(), json!(handoff.commit));
                    fields.insert("created_at".into(), json!(handoff.created_at));
                }
                reviews.push(view);
            }
            _ => {}
        }
    }

    let agents = agents(group, work).await?;
    let ids: Vec<i64> = agents.iter().map(|agent| agent.0).collect();
    let kept = conversations::of_agents(&ids).await?;
    let views = kept
        .iter()
        .filter_map(|conversation| {
            let (id, scope, role) = agents
                .iter()
                .find(|agent| agent.0 == conversation.agent_id())?;
            let mut view = conversation.view();
            view["agent_id"] = json!(id);
            view["role"] = json!(role);
            view["subtask_id"] = json!((*scope != group).then_some(*scope));
            Some(view)
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "checks": task_checks::list(group, work).await?,
        "deliveries": deliveries,
        "reviews": reviews,
        "findings": findings,
        "conversations": views,
        "usage": UsageTotal::of(&kept),
    }))
}

struct Handoff {
    id: i64,
    work: i64,
    agent: i64,
    kind: String,
    commit: String,
    receipt: String,
    created_at: String,
}

async fn handoffs(group: i64, work: Option<i64>) -> HostResult<Vec<Handoff>> {
    sql(
        "SELECT id, work_id, agent_id, kind, commit_sha, receipt, created_at FROM task_handoffs
         WHERE task_id = ?1 AND (?2 IS NULL OR work_id = ?2) ORDER BY id",
    )?
    .bind(group)
    .bind(work)
    .select()
    .await
    .map_err(crate::database_error)?
    .iter()
    .map(|row| {
        use crate::database_error as db;
        Ok(Handoff {
            id: row.try_get(0).map_err(db)?,
            work: row.try_get(1).map_err(db)?,
            agent: row.try_get(2).map_err(db)?,
            kind: row.try_get(3).map_err(db)?,
            commit: row.try_get(4).map_err(db)?,
            receipt: row.try_get(5).map_err(db)?,
            created_at: row.try_get(6).map_err(db)?,
        })
    })
    .collect()
}

/// The agents in scope: each one's ID, scope and role.
async fn agents(group: i64, work: Option<i64>) -> HostResult<Vec<(i64, i64, String)>> {
    sql("SELECT id, scope_id, role FROM task_agents
         WHERE task_id = ?1 AND (?2 IS NULL OR scope_id = ?2) ORDER BY id")?
    .bind(group)
    .bind(work)
    .select()
    .await
    .map_err(crate::database_error)?
    .iter()
    .map(|row| {
        use crate::database_error as db;
        Ok((
            row.try_get(0).map_err(db)?,
            row.try_get(1).map_err(db)?,
            row.try_get(2).map_err(db)?,
        ))
    })
    .collect()
}
