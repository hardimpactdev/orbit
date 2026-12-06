//! Ordered Complete service steps whose inputs depend on admitted, signed observations.
use serde_json::{Value, json};

use crate::engine::{self, StepRow, WRITER, receipt_bound};

use super::{KIND, bind_capture, captured, gateway_db, incompatible};

enum Work {
    Read(StepRow, Value),
    Write(StepRow, Value, String),
}

pub(super) async fn bound(id: i64) -> laravel::Result<bool> {
    let count = gateway_db()?
        .query(
            "select count(*) from operations o
        where o.id=? and o.kind=? and json_extract(o.state,'$.engine.receipt_plan.kind')=?
        and exists (select 1 from json_each(o.state,'$.engine.receipt_plan.steps')
            where json_type(value,'$.capture')='text' or json_type(value,'$.process_id')='integer')",
        )
        .bind(id)
        .bind(KIND)
        .bind(KIND)
        .scalar::<i64>()
        .await?;
    Ok(count == Some(1))
}

fn spec<'a>(plan: &'a Value, step: &StepRow) -> &'a Value {
    &plan["steps"][&step.name]
}

fn result(step: &StepRow, line: &Value, id: i64) -> Option<receipt_bound::Receipt> {
    let response = match (step.action.as_str(), step.success.as_deref()) {
        ("vite.node.install", Some("output")) => "output",
        (_, Some("applied")) => "applied",
        _ => return None,
    };
    receipt_bound::result(
        step,
        line,
        &format!("{id}:{}", step.name),
        response,
        install_changes,
    )
}

fn install_changes(stdout: &str) -> bool {
    serde_json::from_str::<u32>(stdout).is_ok_and(|changes| changes <= 1)
}

pub(super) async fn advance(id: i64, deadline: bool) -> laravel::Result<()> {
    loop {
        let work = {
            let _writer = WRITER.lock().await;
            let mut tx = gateway_db()?.begin().await?;
            engine::claim(&mut tx, id).await?;
            let Some(row) = engine::operation(&mut tx, id).await? else {
                return Ok(());
            };
            let mut state = engine::state_of(&row);
            if engine::TERMINAL.contains(&row.status.as_str())
                || !state["engine"]["finished_ms"].is_null()
            {
                return Ok(());
            }
            let plan = state["engine"]["receipt_plan"].clone();
            let fence = row
                .lock_key
                .as_deref()
                .filter(|fence| plan["fence"] == *fence)
                .ok_or_else(incompatible)?;
            if row.kind != KIND
                || plan["kind"] != KIND
                || state["engine"]["owner"] != "rust"
                || state["swamp_run_id"] != format!("engine-{id}")
            {
                return Err(incompatible());
            }

            let now = engine::now_ms();
            if row.status == "queued" {
                state["engine"]["started_ms"] = json!(now);
                state["engine"]["start_pending"] = json!(false);
                engine::change(
                    &mut tx,
                    id,
                    false,
                    "status='running', started_at=?, dispatched_at=?, state=?",
                    vec![json!(engine::now()), json!(engine::now()), state.clone()],
                )
                .await?;
            }
            let mut steps = engine::steps(&mut tx, id).await?;
            let journal = &state["engine"]["receipt_journal"];
            let publication = &state["engine"]["receipt_publication"];
            if publication.is_object()
                && journal["publication"] == *publication
                && let Some(sent) = steps
                    .iter()
                    .find(|step| step.status == "sent" && publication["step"] == step.name)
            {
                let recovered = if journal["result"] == "absent" {
                    Some(receipt_bound::Receipt::Failed {
                        code: "engine.order_not_run".into(),
                    })
                } else {
                    result(sent, &journal["result"], id)
                };
                if let Some(recovered) = recovered {
                    receipt_bound::record(&mut tx, sent, recovered).await?;
                    steps = engine::steps(&mut tx, id).await?;
                }
            }

            let timed_out = state["engine"]["deadline_ms"]
                .as_i64()
                .is_some_and(|at| now >= at);
            let failure = steps.iter().find(|step| step.status == "failed");
            let interrupted = timed_out || row.cancel_requested_at.is_some();
            let stop = interrupted || failure.is_some();
            let diagnose = |step: &StepRow| {
                !interrupted
                    && failure.is_some_and(|failed| failed.name == "start-unit")
                    && spec(&plan, step)["process_id"].is_i64()
                    && spec(&plan, step)["stable_after"].is_null()
            };
            let cleanup = |step: &StepRow| {
                spec(&plan, step)["cleanup_after"]
                    .as_str()
                    .is_some_and(|name| {
                        steps
                            .iter()
                            .any(|parent| parent.name == name && parent.status == "done")
                    })
            };
            let waiting = steps.iter().find(|step| {
                step.status == "sent"
                    && (!stop
                        || step.first_order_expires_ms.is_some()
                        || cleanup(step)
                        || diagnose(step))
            });
            let next = match waiting {
                Some(step)
                    if (!stop || cleanup(step) || diagnose(step))
                        && deadline
                        && step.resend_at_ms.is_some_and(|at| now >= at) =>
                {
                    Some(step)
                }
                Some(_) => None,
                None => steps.iter().find(|step| {
                    step.status == "pending" && (!stop || cleanup(step) || diagnose(step))
                }),
            };
            let work = if let Some(next) = next {
                let mut step = next.clone();
                let mut admitted = spec(&plan, &step).clone();
                if admitted["action"] != step.action
                    || admitted["node"] != step.node_id
                    || step.target != step.node_id.to_string()
                    || !admitted["input"].is_object()
                {
                    return Err(incompatible());
                }
                bind_capture(&mut admitted, &steps)?;
                match stability(&mut admitted, &step, &steps, now)? {
                    Stability::Ready => {}
                    Stability::Due(due) => {
                        tx.commit().await?;
                        drop(_writer);
                        return engine::schedule_deadline(id, &step.name, 0, due).await;
                    }
                    Stability::Settled => {
                        // The first read already reported a member failure: nothing is left to prove.
                        engine::step_update(
                            &mut tx,
                            step.id,
                            "status='done', done_ms=?, output=''",
                            vec![json!(now)],
                        )
                        .await?;
                        tx.commit().await?;
                        continue;
                    }
                }
                if !receipt_bound::within_replay_window(
                    step.first_order_expires_ms,
                    now + engine::EXPIRES_AFTER_MS as i64,
                ) {
                    engine::step_update(&mut tx, step.id, "resend_at_ms=null", vec![]).await?;
                    None
                } else {
                    step.sends += 1;
                    step.resend_at_ms = Some(now + step.resend_ms);
                    engine::step_update(&mut tx, step.id, "status='sent', sends=?, first_sent_ms=coalesce(first_sent_ms,?), resend_at_ms=?",
                        vec![json!(step.sends),json!(now),json!(step.resend_at_ms)]).await?;
                    engine::change(&mut tx, id, false, "current_step=?", vec![json!(step.name)])
                        .await?;
                    Some(if admitted["expect"].is_object() {
                        Work::Read(step, admitted)
                    } else {
                        Work::Write(step, admitted["input"].take(), fence.to_owned())
                    })
                }
            } else {
                if waiting.is_none() && (stop || steps.iter().all(|step| step.status == "done")) {
                    state["engine"]["receipt_plan"]["steps"] = Value::Null;
                    state["engine"]["receipt_publication"] = Value::Null;
                    state["engine"]["receipt_journal"] = Value::Null;
                    state["engine"]["finished_ms"] = json!(now);
                    let process_failure = steps
                        .iter()
                        .filter(|step| {
                            step.status == "done" && spec(&plan, step)["process_id"].is_i64()
                        })
                        .find_map(|step| {
                            serde_json::from_str::<Value>(step.output.as_deref()?)
                                .ok()
                                .filter(Value::is_object)
                                .map(|failure| (step.name.clone(), failure))
                        });
                    state["engine"]["receipt_outcome"] = json!({
                        "status": if timed_out { "failed" } else if row.cancel_requested_at.is_some() { "cancelled" }
                            else if failure.is_some() || process_failure.is_some() { "failed" } else { "succeeded" },
                        "timed_out": timed_out,
                        "failed_step": match &process_failure {
                            Some((name, _)) => Some(name.as_str()),
                            None => failure.map(|step| step.name.as_str()),
                        },
                        "process_failure": process_failure.as_ref().map(|(_, failure)| failure),
                        "published": steps.iter().any(|step| step.first_order_expires_ms.is_some())
                    });
                    engine::change(
                        &mut tx,
                        id,
                        false,
                        "state=?, current_step=null",
                        vec![state],
                    )
                    .await?;
                }
                None
            };
            tx.commit().await?;
            work
        };
        match work {
            Some(Work::Write(step, mut input, fence)) => {
                engine::put_content(step.node_id, &mut input).await?;
                receipt_bound::publish_step(id, &step, input, &fence).await?;
                return Ok(());
            }
            Some(Work::Read(step, admitted)) => {
                engine::schedule_deadline(
                    id,
                    &step.name,
                    step.sends,
                    step.resend_at_ms.unwrap_or_default(),
                )
                .await?;
                let Some(line) = engine::request_read(
                    id,
                    step.node_id,
                    &step.name,
                    &step.action,
                    admitted["input"].clone(),
                )
                .await?
                else {
                    return Ok(());
                };
                let receipt = observed(&admitted, &line);
                let _writer = WRITER.lock().await;
                let mut tx = gateway_db()?.begin().await?;
                engine::claim(&mut tx, id).await?;
                let current = engine::steps(&mut tx, id)
                    .await?
                    .into_iter()
                    .find(|current| {
                        current.id == step.id
                            && current.status == "sent"
                            && current.sends == step.sends
                    });
                if let Some(current) = current {
                    receipt_bound::record(&mut tx, &current, receipt).await?;
                }
                tx.commit().await?;
            }
            None => return Ok(()),
        }
    }
}

fn observed(spec: &Value, line: &Value) -> receipt_bound::Receipt {
    if spec["process_id"].is_i64()
        && line["status"] == "output"
        && let Some(output) = line["stdout"]
            .as_str()
            .and_then(|stdout| serde_json::from_str::<Value>(stdout).ok())
            .filter(|value| value["active_state"].is_string())
    {
        return receipt_bound::Receipt::Done(member(spec, &output));
    }
    let accepted = line["stdout"]
        .as_str()
        .filter(|stdout| {
            if line["status"] != "output" {
                return false;
            }
            let Ok(value) = serde_json::from_str::<Value>(stdout) else {
                return false;
            };
            spec["expect"].as_object().is_some_and(|expect| {
                expect
                    .iter()
                    .all(|(key, expected)| value.get(key) == Some(expected))
            })
        })
        .and_then(|stdout| {
            if spec["capture"].is_null() {
                Some(String::new())
            } else {
                captured(spec, stdout)
            }
        });
    match accepted {
        Some(output) => receipt_bound::Receipt::Done(output),
        None => receipt_bound::Receipt::Failed {
            code: "engine.evidence_mismatch".into(),
        },
    }
}

enum Stability {
    Ready,
    Due(i64),
    Settled,
}

/// A read with `stable_after` proves that the unit kept running: it waits `delay_ms` after its first read and must see the restart
/// count that read recorded. A service that exits at once while `Restart=` is set reads `active` right after its start.
fn stability(
    spec: &mut Value,
    step: &StepRow,
    steps: &[StepRow],
    now: i64,
) -> laravel::Result<Stability> {
    let Some(first) = spec["stable_after"].as_str() else {
        return Ok(Stability::Ready);
    };
    let delay = spec["delay_ms"]
        .as_i64()
        .filter(|ms| (1..=300_000).contains(ms))
        .ok_or_else(incompatible)?;
    let first = steps
        .iter()
        .find(|other| other.id < step.id && other.name == first && other.status == "done")
        .ok_or_else(incompatible)?;
    let output = first.output.as_deref().unwrap_or_default();
    let Ok(restarts) = output.parse::<u64>() else {
        return if output.starts_with('{') {
            Ok(Stability::Settled)
        } else {
            Err(incompatible())
        };
    };
    let due = first
        .done_ms
        .ok_or_else(incompatible)?
        .saturating_add(delay);
    if now < due {
        return Ok(Stability::Due(due));
    }
    spec["restarts"] = json!(restarts);
    Ok(Stability::Ready)
}

/// What a member read records: its restart count while the unit is active (and, on a second read, still at the first read's
/// count), or else the member failure.
fn member(spec: &Value, output: &Value) -> String {
    let restarts = output["n_restarts"].as_u64();
    let active = output["active_state"] == "active";
    match (&spec["restarts"], restarts) {
        (Value::Null, Some(count)) if active => count.to_string(),
        (pinned, Some(count)) if active && pinned.as_u64() == Some(count) => String::new(),
        _ => process_failure(spec, output).to_string(),
    }
}

fn process_failure(spec: &Value, output: &Value) -> Value {
    let class = |key: &str, allowed: &[&str]| {
        output[key]
            .as_str()
            .filter(|value| allowed.contains(value))
            .unwrap_or("unknown")
    };
    json!({
        "unit": spec["input"]["unit"],
        "process_id": spec["process_id"],
        "ActiveState": class("active_state", &["active", "inactive", "failed", "activating", "deactivating", "reloading", "maintenance"]),
        "SubState": class("sub_state", &["running", "exited", "dead", "failed", "start", "start-pre", "start-post", "auto-restart", "auto-restart-queued", "stop", "stop-post", "stop-sigterm", "stop-sigkill"]),
        "Result": class("result", &["success", "resources", "timeout", "exit-code", "signal", "core-dump", "watchdog", "start-limit-hit", "protocol", "oom-kill", "exec-condition"]),
        "ExecMainStatus": output["exec_main_status"].as_u64().and_then(|value| i32::try_from(value).ok()),
        "NRestarts": output["n_restarts"].as_u64().and_then(|value| i32::try_from(value).ok()),
    })
}

pub(super) async fn on_receipt(id: i64, node: i64, line: Value, name: &str) -> laravel::Result<()> {
    {
        let _writer = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        engine::claim(&mut tx, id).await?;
        if let Some(step) = engine::steps(&mut tx, id)
            .await?
            .into_iter()
            .find(|step| step.name == name && step.node_id == node && step.status == "sent")
            && let Some(receipt) = result(&step, &line, id)
        {
            receipt_bound::record(&mut tx, &step, receipt).await?;
        }
        tx.commit().await?;
    }
    advance(id, false).await
}

#[cfg(test)]
mod tests {
    #[test]
    fn member_failure_uses_admitted_identity_and_public_diagnostics() {
        let spec =
            serde_json::json!({"process_id": 45, "input": {"unit": "orbit-process-45.service"}});
        let answer = serde_json::json!({
            "active_state": "failed",
            "sub_state": "private text",
            "result": "exit-code",
            "exec_main_status": 42,
            "n_restarts": -1,
            "process_id": 99,
        });
        assert_eq!(
            super::process_failure(&spec, &answer),
            serde_json::json!({
                "unit": "orbit-process-45.service",
                "process_id": 45,
                "ActiveState": "failed",
                "SubState": "unknown",
                "Result": "exit-code",
                "ExecMainStatus": 42,
                "NRestarts": null,
            })
        );
    }

    #[test]
    fn member_reads_record_the_restart_count_and_fail_a_crash_loop() {
        use serde_json::json;
        let first = json!({"process_id": 45, "input": {"unit": "orbit-process-45.service"}});
        let running = json!({"active_state": "active", "sub_state": "running", "result": "success",
            "exec_main_status": 0, "n_restarts": 2});
        assert_eq!(super::member(&first, &running), "2");
        let second =
            json!({"process_id": 45, "input": {"unit": "orbit-process-45.service"}, "restarts": 2});
        assert_eq!(super::member(&second, &running), "");
        // Restarted between the reads, or waiting to restart: both are member failures.
        for later in [
            json!({"active_state": "active", "sub_state": "running", "result": "success", "exec_main_status": 0, "n_restarts": 4}),
            json!({"active_state": "activating", "sub_state": "auto-restart", "result": "exit-code", "exec_main_status": 1, "n_restarts": 3}),
        ] {
            let failure: serde_json::Value =
                serde_json::from_str(&super::member(&second, &later)).unwrap();
            assert_eq!(failure["process_id"], 45);
            assert_eq!(failure["NRestarts"], later["n_restarts"]);
        }
        let failed = json!({"active_state": "failed", "sub_state": "failed", "result": "exit-code",
            "exec_main_status": 42, "n_restarts": 0});
        assert!(super::member(&first, &failed).starts_with('{'));
    }

    #[test]
    fn vite_version_install_reports_one_exact_numeric_change_count() {
        assert!(super::install_changes("0"));
        assert!(super::install_changes("1"));
        for invalid in ["2", "-1", "\"1\"", "{\"changes\":1}"] {
            assert!(!super::install_changes(invalid));
        }
    }
}
