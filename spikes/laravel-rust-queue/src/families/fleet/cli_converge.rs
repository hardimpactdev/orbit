//! Converges the admitted CLI and root profile under Fleet's publication lease.
use laravel::db::AnyTransaction;
use serde_json::{Value, json};

use crate::engine::{self, OpRow, StepRow};
use crate::families::{EngineHandler, receipt_plan};

use super::rollout::{acquire_publication, output, phase, release_completed, sha256};

pub(crate) const KIND: &str = "fleet.cli_converge";
pub(crate) const PLAN: &str = "fleet.cli_converge.r1";
pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};

fn release_minor(version: &str) -> Option<u64> {
    let minor = version.strip_prefix("0.")?.strip_suffix(".0")?;
    if minor.starts_with('0')
        || minor.len() > 10
        || !minor.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    minor.parse().ok()
}

fn retain(observed: &Value, pin: &str) -> Option<bool> {
    let desired = release_minor(pin)?;
    if observed["self_update"] != true {
        return Some(false);
    }
    let version = observed["version"].as_str().unwrap_or_default();
    Some(if let Some(minor) = release_minor(version) {
        minor >= desired
    } else {
        version.len() == 40
            && version
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

pub(in crate::families) fn prepare(
    spec: &mut Value,
    step: &StepRow,
    steps: &[StepRow],
) -> Option<bool> {
    let phase = phase(step);
    if phase == "inspect" {
        return Some(true);
    }
    let observed = || output(steps, step.node_id, "inspect");
    if phase == "active" {
        let current = observed()?;
        let pin = spec["version"].as_str()?;
        let keep = retain(&current, pin)?;
        spec["expect"] = if keep {
            json!({"version": current["version"], "self_update": true})
        } else {
            json!({"version": pin, "exact": true})
        };
    }
    if matches!(
        phase,
        "link-before" | "disk-before" | "download" | "candidate" | "publish" | "link-after"
    ) {
        let current = observed()?;
        // Every conditional step carries the same admitted version.
        if retain(&current, spec["version"].as_str()?)? {
            return Some(false);
        }
    }
    match phase {
        "download" => {
            let disk = output(steps, step.node_id, "disk-before")?;
            spec["input"]["expected"] = match disk["state"].as_str()? {
                "absent" => json!("absent"),
                "present" if disk["type"] == "file" => json!({"sha256": sha256(&disk["sha256"])?}),
                _ => return None,
            };
        }
        "publish" => {
            let link = output(steps, step.node_id, "link-before")?;
            spec["input"]["expected"] = match link["state"].as_str()? {
                "absent" => json!({"state": "absent"}),
                "present" if link["type"] == "symlink" => {
                    json!({"state": "symlink", "sha256": sha256(&link["link_sha256"])?})
                }
                _ => return None,
            };
        }
        _ => {}
    }
    Some(true)
}

pub(in crate::families) async fn admit_node(
    tx: &mut AnyTransaction<'_>,
    row: &OpRow,
    step: &StepRow,
    spec: &Value,
) -> laravel::Result<bool> {
    if phase(step) != "inspect" || step.status != "pending" {
        return Ok(true);
    }
    let error = spec["plan_error"].as_str();
    if error.is_some() || spec["skip"].is_string() {
        let status = if error.is_some() { "failed" } else { "skipped" };
        engine::step_update(
            tx,
            step.id,
            "status=?, done_ms=?, error_code=?",
            vec![json!(status), json!(engine::now_ms()), json!(error)],
        )
        .await?;
        return Ok(false);
    }
    acquire_publication(tx, row, step).await
}

fn result(member: &Value, steps: &[StepRow], stop: Option<&str>) -> Value {
    let node = member["node_id"].as_i64().unwrap_or_default();
    let local = |name| {
        steps
            .iter()
            .find(|step| step.node_id == node && phase(step) == name)
    };
    let inspect = local("inspect");
    let failed = steps
        .iter()
        .find(|step| step.node_id == node && step.status == "failed");
    let mut version = Value::Null;
    let (outcome, code, stage, ok) = if inspect
        .is_some_and(|step| step.error_code.as_deref() == Some("node.update_busy"))
    {
        ("deferred", Some("node.update_busy"), "admission", true)
    } else if inspect.is_some_and(|step| step.status == "skipped") {
        ("skipped", None, "admission", true)
    } else if local("profile-after").is_some_and(|step| step.status == "done") {
        version = output(steps, node, "active").map_or(Value::Null, |data| data["version"].clone());
        let installed = local("publish").is_some_and(|step| step.status == "done");
        let configured = local("profile").and_then(|step| step.output.as_deref()) == Some("1");
        (
            if installed || configured {
                "converged"
            } else {
                "unchanged"
            },
            None,
            "cli",
            true,
        )
    } else if let Some(step) = failed {
        let plan_error = member["plan_error"]
            .as_str()
            .filter(|code| step.error_code.as_deref() == Some(*code));
        (
            "failed",
            plan_error.or(Some("cli.install_failed")),
            if plan_error.is_some() {
                "admission"
            } else {
                "cli"
            },
            false,
        )
    } else if let Some(code) = stop.filter(|_| inspect.is_some_and(|step| step.sends != 0)) {
        (
            if code == "operation.cancelled" {
                "cancelled"
            } else {
                "failed"
            },
            Some(code),
            "cli",
            false,
        )
    } else {
        ("pending", None, "admission", false)
    };
    json!({"node_id": node, "outcome": outcome, "error_code": code, "step": stage,
        "ok": ok, "cli_version": version, "agent_version": null})
}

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
        .ok_or_else(|| engine::fail("engine.cli_plan_invalid"))?;
    let rows = json!(
        members
            .iter()
            .map(|member| result(member, steps, stop))
            .collect::<Vec<_>>()
    );
    if state["engine"]["cli_nodes"] == rows {
        return Ok(());
    }
    release_completed(tx, row, &rows).await?;
    state["engine"]["cli_nodes"] = rows;
    engine::change(tx, row.id, false, "state=?", vec![state.clone()]).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_recognized_current_builds_with_help() {
        for (version, help, expected) in [
            ("0.10.0", true, true),
            ("0.11.0", true, true),
            ("0.9.0", true, false),
            ("0.01.0", true, false),
            ("0.10.0", false, false),
            ("0123456789abcdef0123456789abcdef01234567", true, true),
        ] {
            assert_eq!(
                retain(&json!({"version": version, "self_update": help}), "0.10.0"),
                Some(expected)
            );
        }
    }
}
