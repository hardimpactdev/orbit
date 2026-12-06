//! Rolls out an observer to each admitted Node under its publication lease.
use laravel::db::AnyTransaction;
use orbit_executor_core::action::Action;
use serde_json::{Value, json};

use crate::engine::{self, OpRow, StepRow};
use crate::families::{EngineHandler, receipt_plan};

pub(crate) const PLAN: &str = "fleet.rollout.r2";
pub(crate) const KIND: &str = "fleet.rollout";
pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};

pub(super) fn phase(step: &StepRow) -> &str {
    step.name.split_once('-').map_or("", |(_, phase)| phase)
}

pub(super) fn output(steps: &[StepRow], node: i64, phase_name: &str) -> Option<Value> {
    let source = steps
        .iter()
        .find(|step| step.node_id == node && phase(step) == phase_name && step.status == "done")?;
    serde_json::from_str(source.output.as_deref()?).ok()
}

fn invocation(value: &Value) -> Option<&str> {
    value["invocation_id"].as_str().filter(|id| {
        id.len() == 32
            && id.bytes().all(|byte| byte.is_ascii_hexdigit())
            && *id != "00000000000000000000000000000000"
    })
}

fn digest(value: &Value) -> Option<&str> {
    sha256(&value["sha256"])
}

pub(super) fn sha256(value: &Value) -> Option<&str> {
    value.as_str().filter(|digest| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

pub(in crate::families) fn prepare(
    spec: &mut Value,
    step: &StepRow,
    steps: &[StepRow],
) -> Option<bool> {
    let node = step.node_id;
    match step.action.parse::<Action>().ok()? {
        Action::FileDownloadEnsure => {
            let disk = output(steps, node, "disk-before")?;
            spec["input"]["expected"] = json!({"sha256": digest(&disk)?});
        }
        Action::SystemdUnitRestart => {
            let policy = output(steps, node, "policy")?;
            let running = match policy["invocation_id"].as_str()? {
                "" => "",
                _ => invocation(&policy)?,
            };
            let download = output(steps, node, "download")?;
            if let Some(live) = output(steps, node, "live-before") {
                if invocation(&live)? != running {
                    return None;
                }
                if download["changes"] == 0 && digest(&live)? == digest(&download)? {
                    return Some(false);
                }
            }
            spec["input"]["enabled"] = json!(policy["unit_file_state"] == "enabled");
            spec["input"]["expect_invocation"] = json!(running);
        }
        Action::SystemdUnitExecutableRead if phase(step) == "live-after" => {
            let live =
                output(steps, node, "restart").or_else(|| output(steps, node, "live-before"))?;
            spec["input"]["expect_invocation"] = json!(invocation(&live)?);
        }
        _ => {}
    }
    Some(true)
}

pub(in crate::families) fn mutation_evidence(
    step: &StepRow,
    steps: &[StepRow],
    stdout: &str,
) -> bool {
    let Ok(data) = serde_json::from_str::<Value>(stdout) else {
        return false;
    };
    match phase(step) {
        "download" => matches!(data["changes"].as_u64(), Some(0 | 1)),
        "restart" => {
            let before = output(steps, step.node_id, "policy");
            matches!(
                data["restarted"].as_str(),
                Some("now" | "already" | "recovered")
            ) && invocation(&data).is_some()
                && invocation(&data) != before.as_ref().and_then(invocation)
        }
        _ => false,
    }
}

pub(in crate::families) async fn admit_node(
    tx: &mut AnyTransaction<'_>,
    row: &OpRow,
    step: &StepRow,
) -> laravel::Result<bool> {
    if phase(step) != "disk-before" || step.status != "pending" {
        return Ok(true);
    }
    acquire_publication(tx, row, step).await
}

pub(super) async fn acquire_publication(
    tx: &mut AnyTransaction<'_>,
    row: &OpRow,
    step: &StepRow,
) -> laravel::Result<bool> {
    let inserted = tx
        .query("insert into fleet_publication_leases (node_id, operation_id) values (?, ?) on conflict(node_id) do nothing")
        .bind(step.node_id)
        .bind(row.id)
        .statement()
        .await?
        .rows_affected();
    if inserted == 1 {
        return Ok(true);
    }
    tx.query(
        "update operation_engine_steps set status='skipped', done_ms=?, updated_at=?,
         error_code='node.update_busy' where operation_id=? and node_id=? and status='pending'",
    )
    .bind(engine::now_ms())
    .bind(engine::now())
    .bind(row.id)
    .bind(step.node_id)
    .statement()
    .await?;
    Ok(false)
}

fn result(member: &Value, steps: &[StepRow], stop: Option<&str>) -> Value {
    let node = member["node_id"].as_i64().unwrap_or_default();
    let local = |phase_name: &str| {
        steps
            .iter()
            .find(|step| step.node_id == node && phase(step) == phase_name)
    };
    let failed = steps
        .iter()
        .find(|step| step.node_id == node && step.status == "failed" && step.optional == 0);
    let (outcome, code, stage, ok) = if local("disk-before")
        .is_some_and(|step| step.error_code.as_deref() == Some("node.update_busy"))
    {
        ("deferred", Some("node.update_busy"), "admission", true)
    } else if local("live-stable").is_some_and(|step| step.status == "done") {
        // `live-after` proves the new executable runs; `live-stable` proves it keeps running.
        let changed = output(steps, node, "download").is_some_and(|data| data["changes"] == 1)
            || local("restart").is_some_and(|step| step.status == "done");
        (
            if changed { "converged" } else { "unchanged" },
            None,
            "verify",
            true,
        )
    } else if let Some(step) = failed {
        let (code, stage) = match phase(step) {
            "disk-before" | "download" => ("agent.download_failed", "agent"),
            "policy" | "restart" => ("agent.restart_failed", "agent"),
            _ => ("agent.observer_unhealthy", "verify"),
        };
        ("failed", Some(code), stage, false)
    } else if let Some(code) = stop.filter(|_| {
        steps
            .iter()
            .any(|step| step.node_id == node && step.sends != 0)
    }) {
        let outcome = if code == "operation.cancelled" {
            "cancelled"
        } else {
            "failed"
        };
        (outcome, Some(code), "agent", false)
    } else {
        ("pending", None, "admission", false)
    };
    json!({
        "node_id": node, "outcome": outcome, "error_code": code, "step": stage, "ok": ok,
        "cli_version": null,
        "agent_version": if stage == "verify" && ok { &member["agent"]["version"] } else { &Value::Null },
    })
}

/// Commit each completed result and release its Node before the next dispatch.
pub(in crate::families) async fn checkpoint(
    tx: &mut AnyTransaction<'_>,
    row: &OpRow,
    state: &mut Value,
    steps: &[StepRow],
    stop: Option<&str>,
) -> laravel::Result<()> {
    let input: Value = serde_json::from_str(&row.input).map_err(engine::fail)?;
    let members = input["nodes"]
        .as_array()
        .filter(|nodes| nodes.len() == 2)
        .ok_or_else(|| engine::fail("engine.rollout_plan_invalid"))?;
    let rows = members
        .iter()
        .map(|member| result(member, steps, stop))
        .collect::<Vec<_>>();
    let rows = json!(rows);
    if state["engine"]["rollout_nodes"] == rows {
        return Ok(());
    }
    release_completed(tx, row, &rows).await?;
    state["engine"]["rollout_nodes"] = rows;
    engine::change(tx, row.id, false, "state=?", vec![state.clone()]).await
}

pub(super) async fn release_completed(
    tx: &mut AnyTransaction<'_>,
    row: &OpRow,
    rows: &Value,
) -> laravel::Result<()> {
    for result in rows
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["outcome"] != "pending")
    {
        tx.query("delete from fleet_publication_leases where node_id=? and operation_id=?")
            .bind(result["node_id"].as_i64())
            .bind(row.id)
            .statement()
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PIN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OLD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const INVOCATION: &str = "11111111111111111111111111111111";
    const NEW_INVOCATION: &str = "22222222222222222222222222222222";

    fn step(node: i64, phase: &str, action: &str, output: Option<Value>) -> StepRow {
        StepRow {
            id: 1,
            name: format!("{node}-{phase}"),
            node_id: node,
            action: action.to_owned(),
            target: node.to_string(),
            after: "[]".into(),
            status: if output.is_some() { "done" } else { "pending" }.into(),
            sends: i64::from(output.is_some()),
            budget_ms: 20_000,
            resend_ms: 10_000,
            first_sent_ms: None,
            resend_at_ms: None,
            done_ms: None,
            output: output.map(|value| value.to_string()),
            error_code: None,
            first_order_expires_ms: None,
            optional: 0,
            on_failure: 0,
            success: None,
        }
    }

    #[test]
    fn download_uses_the_same_nodes_observed_disk_revision() {
        let before = [
            step(
                2,
                "disk-before",
                "file.read",
                Some(json!({"state": "present", "type": "file", "sha256": OLD})),
            ),
            step(
                3,
                "disk-before",
                "file.read",
                Some(json!({"state": "present", "type": "file", "sha256": PIN})),
            ),
        ];
        let download = step(3, "download", "file.download.ensure", None);
        let mut spec = json!({"input": {"sha256": PIN}});
        assert_eq!(prepare(&mut spec, &download, &before), Some(true));
        assert_eq!(spec["input"]["expected"], json!({"sha256": PIN}));
        assert_eq!(prepare(&mut spec, &download, &before[..1]), None);
    }

    #[test]
    fn restart_preserves_policy_and_skips_a_current_invocation() {
        let mut steps = vec![
            step(
                3,
                "download",
                "file.download.ensure",
                Some(json!({"sha256": PIN, "changes": 0})),
            ),
            step(
                3,
                "live-before",
                "systemd.unit.executable.read",
                Some(json!({"sha256": PIN, "invocation_id": INVOCATION})),
            ),
            step(
                3,
                "policy",
                "systemd.unit.read",
                Some(json!({"unit_file_state": "enabled", "invocation_id": INVOCATION})),
            ),
        ];
        let restart = step(3, "restart", "systemd.unit.restart", None);
        let mut spec = json!({"input": {}});
        assert_eq!(prepare(&mut spec, &restart, &steps), Some(false));
        // A current file with an older live executable still needs a restart.
        steps[1].output = Some(json!({"sha256": OLD, "invocation_id": INVOCATION}).to_string());
        assert_eq!(prepare(&mut spec, &restart, &steps), Some(true));
        assert_eq!(
            spec["input"],
            json!({"enabled": true, "expect_invocation": INVOCATION})
        );
        let stale = json!({"restarted": "now", "invocation_id": INVOCATION});
        let new = json!({"restarted": "now", "invocation_id": NEW_INVOCATION});
        assert!(!mutation_evidence(&restart, &steps, &stale.to_string()));
        assert!(mutation_evidence(&restart, &steps, &new.to_string()));
        steps[2].output = Some(
            json!({"unit_file_state": "enabled", "invocation_id": NEW_INVOCATION}).to_string(),
        );
        assert_eq!(prepare(&mut spec, &restart, &steps), None);
    }

    #[test]
    fn results_keep_later_nodes_pending_after_a_failure() {
        let first = json!({"node_id": 2, "agent": {"version": "1.0.0"}});
        let second = json!({"node_id": 3, "agent": {"version": "1.0.0"}});
        let mut first_step = step(2, "restart", "systemd.unit.restart", None);
        first_step.status = "failed".into();
        let steps = [first_step, step(3, "disk-before", "file.read", None)];
        assert_eq!(
            result(&first, &steps, None)["error_code"],
            "agent.restart_failed"
        );
        assert_eq!(result(&second, &steps, None)["outcome"], "pending");
    }

    #[test]
    fn a_node_converges_only_once_its_agent_stays_up() {
        let member = json!({"node_id": 2, "agent": {"version": "1.0.0"}});
        let restart = step(
            2,
            "restart",
            "systemd.unit.restart",
            Some(json!({"restarted": "now"})),
        );
        let live = step(
            2,
            "live-after",
            "systemd.unit.executable.read",
            Some(json!({"active_state": "active"})),
        );
        let restarts = step(
            2,
            "live-restarts",
            "systemd.unit.read",
            Some(json!({"active_state": "active", "n_restarts": 0})),
        );
        let mut stable = step(2, "live-stable", "systemd.unit.read", None);
        let steps = [
            restart.clone(),
            live.clone(),
            restarts.clone(),
            stable.clone(),
        ];
        assert_eq!(result(&member, &steps, None)["outcome"], "pending");
        stable.status = "failed".into();
        let steps = [
            restart.clone(),
            live.clone(),
            restarts.clone(),
            stable.clone(),
        ];
        let failed = result(&member, &steps, None);
        assert_eq!(
            (&failed["outcome"], &failed["error_code"], &failed["step"]),
            (
                &json!("failed"),
                &json!("agent.observer_unhealthy"),
                &json!("verify")
            )
        );
        stable.status = "done".into();
        let steps = [restart, live, restarts, stable];
        let converged = result(&member, &steps, None);
        assert_eq!(
            (&converged["outcome"], &converged["ok"]),
            (&json!("converged"), &json!(true))
        );
    }
}
