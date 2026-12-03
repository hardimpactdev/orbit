//! Executes an immutable, PHP-admitted graph of signed single-resource steps.
use serde_json::{Value, json};

use super::conn_tasks::environment_restart as restart;
use super::instance::{clone, create, migrate, restore};
use super::instance::seed_copy;
use super::instance::transfer;

use crate::{
    activity_http::gateway_db,
    engine::{self, OpRow, StepRow, WRITER, receipt_bound},
};

fn plan(row: &OpRow, state: &Value) -> laravel::Result<Value> {
    let plan = state["engine"]["receipt_plan"].clone();
    if state["engine"]["owner"] != "rust"
        || state["swamp_run_id"] != format!("engine-{}", row.id)
        || plan["kind"] != row.kind
        || plan["fence"].as_str().is_none()
        || row.lock_key.as_deref() != plan["fence"].as_str()
    {
        return Err(engine::fail("engine.fence_missing"));
    }
    Ok(plan)
}

fn evidence(spec: &Value, stdout: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(stdout) else {
        return false;
    };
    spec["expect"].as_object().is_some_and(|fields| {
        fields.iter().all(|(key, expected)| {
            if key == "execute" {
                return expected == true
                    && value["mode"]
                        .as_str()
                        .and_then(|mode| u32::from_str_radix(mode, 8).ok())
                        .is_some_and(|mode| mode & 0o111 != 0);
            }
            value.get(key) == Some(expected)
        })
    })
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
            let plan = plan(&row, &state)?;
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
            apply_journal(&mut tx, id, &state, &plan, &mut steps).await?;
            if steps.is_empty() {
                return Err(engine::fail("engine.steps_missing"));
            }
            let timed_out = state["engine"]["deadline_ms"]
                .as_i64()
                .is_some_and(|at| now >= at);
            let stop = timed_out
                || row.cancel_requested_at.is_some()
                || steps
                    .iter()
                    .any(|step| step.status == "failed" && step.optional == 0);
            let conn_restart = row.kind == restart::KIND;
            let seed = row.kind == seed_copy::KIND;
            let transferring = row.kind == transfer::KIND;
            let migrating = row.kind == migrate::KIND;
            let cloning = row.kind == clone::KIND;
            let creating = row.kind == create::KIND;
            if seed && !stop && seed_copy::expand_release(&mut tx, &row, &steps, &mut state).await? {
                engine::change(&mut tx, id, false, "state=?", vec![state]).await?;
                tx.commit().await?;
                continue;
            }
            let settled = conn_restart.then(|| restart::settled(&steps)).flatten();
            let spec = |step: &StepRow| &plan["steps"][&step.name];
            let cleanup = |step: &StepRow| {
                let requested = spec(step)["cleanup_after"].as_str().is_some_and(|parent| {
                    steps
                        .iter()
                        .any(|other| other.name == parent && other.status == "done")
                });
                requested && spec(step)["only_before"].as_str().is_none_or(|guard| {
                    steps
                        .iter()
                        .any(|other| other.name == guard && other.first_order_expires_ms.is_none())
                }) && spec(step)["before_cutover"].as_str().is_none_or(|guard| {
                    steps.iter().any(|other| other.name == guard
                        && (transferring && other.status != "done"
                            || migrating && other.first_order_expires_ms.is_none()))
                })
                    && (spec(step)["requires_route_restore"] != true
                        || transferring && transfer::route_restored(&steps)
                        || migrating && migrate::route_restored(&steps))
            };
            let waiting = steps.iter().find(|step| {
                step.status == "sent"
                    && (!stop || step.first_order_expires_ms.is_some() || cleanup(step)
                        || transferring && transfer::is_local(step))
            });
            if let Some(step) = waiting.filter(|step| transferring && transfer::is_local(step)) {
                if stop {
                    if !transfer::relay_active(id) {
                        receipt_bound::record(&mut tx, step, receipt_bound::Receipt::Failed {
                            code: "instance.transfer_archive_stopped".into(),
                        }).await?;
                        tx.commit().await?;
                        continue;
                    }
                    transfer::stop_relay(id);
                }
                if transfer::relay_active(id) {
                    tx.commit().await?;
                    drop(_writer);
                    engine::schedule_deadline(id, &step.name, step.sends, now + 10_000).await?;
                    return Ok(());
                }
            }
            if let Some(step) = waiting.filter(|step| {
                seed && step.first_order_expires_ms.is_some()
                    && (stop || step.first_sent_ms.is_some_and(|first| now >= first + step.budget_ms))
            }) {
                // A delivered push may still be open. Keep the seed hold and ask PHP to
                // consult the actual Node's journal again without issuing another order.
                tx.commit().await?;
                drop(_writer);
                engine::schedule_deadline(id, &format!("reconcile-{}", step.name), step.sends, now + 10_000).await?;
                return Ok(());
            }
            let next = match waiting {
                _ if settled.is_some() => None,
                Some(step)
                    if (!stop || cleanup(step))
                        && deadline
                        && step.resend_at_ms.is_some_and(|at| now >= at) =>
                {
                    Some(step)
                }
                Some(_) => None,
                None => steps.iter().find(|step| {
                    step.status == "pending"
                        && if stop {
                            cleanup(step)
                        } else {
                            spec(step)["only_before"].is_null() && spec(step)["before_cutover"].is_null() && (!creating || spec(step)["cleanup_after"].is_null())
                        }
                }),
            };
            let work = if let Some(step) = next {
                let mut spec = spec(step).clone();
                let restore = row.kind == restore::KIND;
                if spec["action"] != step.action
                    || spec["node"] != step.node_id
                    || step.target != if (restore || transferring || migrating || cloning || creating) && step.node_id == 0 { "gateway".into() } else { step.node_id.to_string() }
                    || !spec["input"].is_object()
                {
                    return Err(engine::fail("engine.order_invalid"));
                }
                if transferring || migrating && spec["transfer"] == "caddy" {
                    transfer::resolve(step, &mut spec, &steps)?;
                }
                if migrating {
                    if let Err(error) = migrate::resolve(step, &mut spec, &steps) {
                        if step.first_order_expires_ms.is_some() {
                            return Err(error);
                        }
                        engine::step_update(&mut tx, step.id, "status='failed', done_ms=?, error_code=?, resend_at_ms=null",
                            vec![json!(now), json!("instance.migrate_checkout_binding_invalid")]).await?;
                        tx.commit().await?;
                        continue;
                    }
                    if migrate::is_restoration(&step) {
                        spec["restored"] = json!(migrate::recovery_ready(&steps));
                    }
                }
                if seed && !seed_copy::resolve(&row, &steps, step, &mut spec)? {
                    if step.first_order_expires_ms.is_some() {
                        return Err(engine::fail("instance.seed_plan_changed"));
                    }
                    engine::step_update(
                        &mut tx,
                        step.id,
                        "status='skipped', done_ms=?",
                        vec![json!(now)],
                    )
                    .await?;
                    tx.commit().await?;
                    continue;
                }
                if conn_restart && step.name == "restart" {
                    let guard = restart::guard(&steps)
                        .map_err(|_| engine::fail("conn.restart_guard_missing"))?;
                    if let Some(fields) = guard.as_object() {
                        for (field, value) in fields {
                            spec["input"][field] = value.clone();
                        }
                    }
                }
                if !receipt_bound::within_replay_window(
                    step.first_order_expires_ms,
                    now + engine::EXPIRES_AFTER_MS as i64,
                ) {
                    engine::step_update(&mut tx, step.id, "resend_at_ms=null", vec![]).await?;
                    None
                } else {
                    let mut step = step.clone();
                    step.sends += 1;
                    step.status = "sent".into();
                    step.first_sent_ms.get_or_insert(now);
                    step.resend_at_ms = Some(now + step.resend_ms);
                    engine::step_update(&mut tx, step.id,
                        "status='sent', sends=?, first_sent_ms=coalesce(first_sent_ms,?), resend_at_ms=?",
                        vec![json!(step.sends), json!(now), json!(step.resend_at_ms)]).await?;
                    crate::engine::change(
                        &mut tx,
                        id,
                        false,
                        "current_step=?",
                        vec![json!(step.name)],
                    )
                    .await?;
                    let context = (restore || cloning || creating || spec["transfer_preparation"].is_object()).then(|| {
                        let input: Value = serde_json::from_str(&row.input).map_err(engine::fail)?;
                        Ok::<_, laravel::Error>((input, restore::outputs(&steps)))
                    }).transpose()?;
                    Some((
                        step,
                        spec,
                        conn_restart,
                        cloning,
                        creating,
                        plan["fence"].as_str().unwrap_or_default().to_owned(),
                        context,
                    ))
                }
            } else {
                let completed = steps.iter().all(|step| {
                    matches!(step.status.as_str(), "done" | "failed" | "skipped")
                        || spec(step)["only_before"].is_string()
                        || spec(step)["before_cutover"].is_string()
                        || creating && spec(step)["cleanup_after"].is_string()
                });
                if waiting.is_none() && (stop || completed || settled.is_some()) {
                    let failed = steps.iter().find(|step| step.status == "failed");
                    state["engine"]["receipt_plan"]["steps"] = Value::Null;
                    state["engine"]["receipt_publication"] = Value::Null;
                    state["engine"]["receipt_journal"] = Value::Null;
                    state["engine"]["finished_ms"] = json!(now);
                    if let Some(result) = &settled {
                        state["engine"]["restart_result"] = result.clone();
                        for step in steps.iter().filter(|step| step.status == "pending") {
                            engine::step_update(
                                &mut tx,
                                step.id,
                                "status='skipped', done_ms=?",
                                vec![json!(now)],
                            )
                            .await?;
                        }
                    }
                    state["engine"]["receipt_outcome"] = json!({
                        "status": if timed_out { "failed" }
                            else if row.cancel_requested_at.is_some() { "cancelled" } else if failed.is_some() && settled.is_none() { "failed" } else { "succeeded" },
                        "timed_out": timed_out,
                        "failed_step": failed.map(|step| step.name.as_str()),
                        "published": steps.iter().any(|step| step.first_order_expires_ms.is_some()),
                    });
                    if cloning && state["engine"]["receipt_outcome"]["status"] == "succeeded" {
                        let input: Value = serde_json::from_str(&row.input).map_err(engine::fail)?;
                        state["engine"]["receipt_outcome"]["result"] = clone::report(&input, &restore::outputs(&steps))?;
                    }
                    if creating && state["engine"]["receipt_outcome"]["status"] == "succeeded" {
                        let input: Value = serde_json::from_str(&row.input).map_err(engine::fail)?;
                        state["engine"]["receipt_outcome"]["result"] = create::report(&input, &restore::outputs(&steps))?;
                    }
                    if migrating {
                        let input: Value = serde_json::from_str(&row.input).map_err(engine::fail)?;
                        let success = state["engine"]["receipt_outcome"]["status"] == "succeeded";
                        let node = input["node_id"].as_i64().ok_or_else(|| engine::fail("instance.migrate_checkout_binding_invalid"))?;
                        state["engine"]["receipt_outcome"]["result"] = migrate::report(&input, &steps, success, node)?;
                    }
                    if seed {
                        state["engine"]["receipt_outcome"]["targets"] =
                            json!(seed_copy::reports(&row, &steps)?);
                    }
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
        let Some((step, spec, conn_restart, cloning, creating, fence, context)) = work else {
            return Ok(());
        };
        if let Some((input, outputs)) = context {
            let executed = if creating {
                create::execute(id, &step, &spec, &fence, &input, &outputs).await?
            } else if spec["transfer_preparation"].is_object() {
                transfer::prepare(id, &step, &spec, &fence, &input, &outputs).await?
            } else if cloning {
                clone::execute(id, &step, &spec, &fence, &input, &outputs).await?
            } else {
                restore::execute(id, &step, &spec, &fence, &input, &outputs).await?
            };
            if !executed {
                return Ok(());
            }
        } else if migrate::is_restoration(&step) {
            let receipt = if spec["restored"] == true {
                receipt_bound::Receipt::Done(String::new())
            } else {
                receipt_bound::Receipt::Failed { code: "instance.migrate_restoration_unverified".into() }
            };
            if !restore::record(id, &step, receipt).await? {
                return Ok(());
            }
        } else if transfer::confirms_publication(&step) && spec["transfer"] == "confirm-publication" {
            if !restore::record(id, &step, receipt_bound::Receipt::Done(String::new())).await? {
                return Ok(());
            }
        } else if transfer::is_local(&step) && spec["transfer"] == "relay" {
            transfer::queue_relay(id, &step, &fence, spec["input"].clone()).await?;
            return Ok(());
        } else if spec["expect"].is_null() && spec["transfer"] != "layout"
            && !matches!(spec["migrate"].as_str(), Some("image" | "checkout" | "runtime-source" | "retention-parent" | "source-git" | "guest-git" | "seed-read" | "seed-inventory")) {
            let mut input = spec["input"].clone();
            engine::put_content(step.node_id, &mut input).await?;
            if !receipt_bound::publish_step(id, &step, input, &fence).await? {
                return Ok(());
            }
        } else {
            if !read(id, &step, &spec, conn_restart).await? {
                return Ok(());
            }
        }
    }
}

async fn read(id: i64, step: &StepRow, spec: &Value, conn_restart: bool) -> laravel::Result<bool> {
    let schedule = if conn_restart && step.name == "label" {
        "label-watchdog"
    } else {
        &step.name
    };
    engine::schedule_deadline(
        id,
        schedule,
        step.sends,
        step.resend_at_ms.unwrap_or_default(),
    )
    .await?;
    let result = if !seed_copy::qualify(spec).await? {
        Some(receipt_bound::Receipt::Failed { code: "instance.seed_cohort_unsupported".into() })
    } else if conn_restart {
        restart::read(id, step, spec).await
    } else {
        let result = engine::request_read(
            id,
            step.node_id,
            &step.name,
            &step.action,
            spec["input"].clone(),
        )
        .await;
        match result {
            outcome if spec["migrate"] == "boot-systemd" => {
                if outcome.ok().flatten().is_some_and(|line| {
                    line["status"] == "output" && line["stdout"].as_str().is_some_and(|stdout| evidence(spec, stdout))
                }) {
                    Some(receipt_bound::Receipt::Done(String::new()))
                } else if step.first_sent_ms.is_some_and(|first| first + step.budget_ms <= engine::now_ms()) {
                    Some(receipt_bound::Receipt::Failed { code: "instance.migrate_guest_boot_timeout".into() })
                } else {
                    None
                }
            }
            Ok(Some(line)) if spec["seed"].is_object() && line["status"] == "output" => {
                line["stdout"]
                    .as_str()
                    .map(|stdout| seed_copy::read_receipt(step, spec, stdout))
            }
            Ok(Some(line)) if spec["transfer"] == "layout" && line["status"] == "output" => {
                Some(match line["stdout"].as_str() {
                    Some(stdout) if transfer::output_evidence(stdout, "layout", &spec["input"]) =>
                        receipt_bound::Receipt::Done(stdout.to_owned()),
                    _ => receipt_bound::Receipt::Failed { code: "engine.evidence_mismatch".into() },
                })
            }
            Ok(Some(line)) if matches!(spec["migrate"].as_str(), Some("image" | "checkout" | "runtime-source" | "retention-parent")) => {
                let phase = spec["migrate"].as_str().unwrap_or_default();
                Some(match line["stdout"].as_str() {
                    Some(stdout) if line["status"] == "output"
                        && migrate::evidence(phase, &spec["input"], stdout) =>
                        receipt_bound::Receipt::Done(stdout.to_owned()),
                    _ => receipt_bound::Receipt::Failed { code: "engine.evidence_mismatch".into() },
                })
            }
            Ok(Some(line)) if matches!(spec["migrate"].as_str(), Some("source-git" | "guest-git")) => {
                let evidence = line["stdout"].as_str().filter(|_| line["status"] == "output")
                    .and_then(|stdout| migrate::git_evidence(step, spec, stdout).ok());
                Some(evidence.map_or_else(
                    || receipt_bound::Receipt::Failed { code: "engine.evidence_mismatch".into() },
                    receipt_bound::Receipt::Done,
                ))
            }
            Ok(Some(line)) if spec["migrate"] == "seed-read" && line["status"] == "output" => {
                Some(line["stdout"].as_str().and_then(|stdout| migrate::seed_evidence(spec, stdout)).map_or_else(
                    || receipt_bound::Receipt::Failed { code: "engine.evidence_mismatch".into() },
                    receipt_bound::Receipt::Done,
                ))
            }
            Ok(Some(line)) if spec["migrate"] == "seed-inventory" && line["status"] == "output" => {
                Some(line["stdout"].as_str().and_then(migrate::seed_inventory).map_or_else(
                    || receipt_bound::Receipt::Failed { code: "engine.evidence_mismatch".into() },
                    receipt_bound::Receipt::Done,
                ))
            }
            Ok(Some(line)) if spec["migrate"] == "seed-material" && line["status"] == "output" => {
                Some(match line["stdout"].as_str() {
                    Some(stdout) if evidence(spec, stdout) => receipt_bound::Receipt::Done(stdout.into()),
                    _ => receipt_bound::Receipt::Failed { code: "engine.evidence_mismatch".into() },
                })
            }
            Ok(Some(line)) if spec["migrate"] == "guest-owned" && line["status"] == "output" => {
                Some(if line["stdout"].as_str().is_some_and(|stdout| migrate::guest_owned(spec, stdout)) {
                    receipt_bound::Receipt::Done(String::new())
                } else {
                    receipt_bound::Receipt::Failed { code: "engine.evidence_mismatch".into() }
                })
            }
            Ok(Some(line))
                if spec["transfer"] == "destination-probe"
                    && step.action == "http.probe"
                    && line["status"] == "applied"
                    && line["changes"] == 0 =>
            {
                Some(receipt_bound::Receipt::Done(String::new()))
            }
            Ok(None) | Err(_)
                if spec["seed"].is_object()
                    && step
                        .first_sent_ms
                        .is_some_and(|first| first + step.budget_ms <= engine::now_ms()) =>
            {
                Some(receipt_bound::Receipt::Failed {
                    code: "instance.seed_read_timed_out".into(),
                })
            }
            Ok(Some(line))
                if line["status"] == "output"
                    && line["stdout"].as_str().is_some_and(|s| evidence(spec, s)) =>
            {
                Some(receipt_bound::Receipt::Done(String::new()))
            }
            Ok(Some(_)) => Some(receipt_bound::Receipt::Failed {
                code: "engine.evidence_mismatch".into(),
            }),
            _ => None,
        }
    };
    let result_recorded = result.is_some();
    let poll = conn_restart && step.name == "label" && result.is_none();
    let poll_at = engine::now_ms() + 1_000;
    {
        let _writer = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        engine::claim(&mut tx, id).await?;
        let current = engine::steps(&mut tx, id)
            .await?
            .into_iter()
            .find(|current| {
                current.id == step.id && current.status == "sent" && current.sends == step.sends
            });
        if let Some(current) = current {
            if let Some(result) = result {
                receipt_bound::record(&mut tx, &current, result).await?;
            } else if poll {
                engine::step_update(&mut tx, current.id, "resend_at_ms=?", vec![json!(poll_at)])
                    .await?;
            }
        }
        tx.commit().await?;
    }
    if poll {
        // Keep the 10-second watchdog separate from the next normal poll.
        engine::schedule_deadline(id, &step.name, step.sends, poll_at).await?;
    }
    Ok(result_recorded)
}

pub(super) async fn on_receipt(node: i64, line: Value) -> laravel::Result<()> {
    let Some((id, name)) = engine::receipt_step(&line)? else {
        return Ok(());
    };
    {
        let _writer = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        engine::claim(&mut tx, id).await?;
        let Some(row) = engine::operation(&mut tx, id).await? else {
            return Ok(());
        };
        let state = engine::state_of(&row);
        if row.status != "running" || !state["engine"]["finished_ms"].is_null() {
            return Ok(());
        }
        let plan = plan(&row, &state)?;
        let steps = engine::steps(&mut tx, id).await?;
        let Some(step) = steps
            .iter()
            .find(|step| step.name == name && step.node_id == node && step.status == "sent")
        else {
            return Ok(());
        };
        let spec = &plan["steps"][&name];
        if spec["action"] != step.action || !spec["expect"].is_null() {
            return Ok(());
        }
        let Some(result) = mutation_result(step, &line, &format!("{id}:{name}"), spec, &steps)
        else {
            return Ok(());
        };
        receipt_bound::record(&mut tx, step, result).await?;
        tx.commit().await?;
    }
    advance(id, false).await
}

fn mutation_result(
    step: &StepRow,
    line: &Value,
    identity: &str,
    spec: &Value,
    steps: &[StepRow],
) -> Option<receipt_bound::Receipt> {
    if spec["migrate"] == "recheck" {
        return receipt_bound::result(step, line, identity, "output", |stdout| {
            migrate::recheck(step, &spec["input"], stdout, steps)
        });
    }
    if let Some(phase @ ("pack" | "stage" | "retention-root" | "unpack" | "runtime-pack" | "runtime-unpack")) = spec["migrate"].as_str() {
        return receipt_bound::result(step, line, identity, "output", |stdout| {
            migrate::evidence(phase, &spec["input"], stdout)
        });
    }
    if let Some(phase @ ("pack" | "stage" | "unpack")) = spec["transfer"].as_str() {
        return receipt_bound::result(step, line, identity, "output", |stdout| {
            transfer::output_evidence(stdout, phase, &spec["input"])
        });
    }
    if let Some(mode @ ("output" | "applied")) = spec["restore"].as_str()
        .or_else(|| spec["clone"].as_str())
        .or_else(|| spec["create"].as_str())
        .or_else(|| spec["transfer_preparation"]["mode"].as_str()) {
        return receipt_bound::result(step, line, identity, mode, |stdout| {
            restore::output_evidence(&step.action, stdout)
        });
    }
    let output = spec["receipt_expect"].is_object();
    receipt_bound::result(
        step,
        line,
        identity,
        if output { "output" } else { "applied" },
        |stdout| {
            if spec["receipt_expect"]["restart_receipt"] == true {
                restart::guard(steps).is_ok_and(|guard| {
                    restart::restart_evidence(stdout, &guard["expect_invocation"])
                })
            } else {
                evidence(&json!({"expect": spec["receipt_expect"]}), stdout)
            }
        },
    )
}

async fn apply_journal(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    state: &Value,
    plan: &Value,
    steps: &mut [StepRow],
) -> laravel::Result<()> {
    let last = &state["engine"]["receipt_publication"];
    let journal = &state["engine"]["receipt_journal"];
    if last.is_null() || journal["publication"] != *last {
        return Ok(());
    }
    let Some(index) = steps.iter().position(|step| {
        last["step"] == step.name && step.status == "sent" && step.first_order_expires_ms.is_some()
    }) else {
        return Ok(());
    };
    let mut step = steps[index].clone();
    let spec = &plan["steps"][&step.name];
    let receipt = match journal["result"].as_str() {
        Some("absent") => {
            engine::step_update(tx, step.id, "first_order_expires_ms=null", vec![]).await?;
            step.first_order_expires_ms = None;
            Some(receipt_bound::Receipt::Failed {
                code: "engine.order_not_run".into(),
            })
        }
        _ => mutation_result(
            &step,
            &journal["result"],
            &format!("{id}:{}", step.name),
            spec,
            steps,
        ),
    };
    if let Some(receipt) = receipt {
        steps[index].status = match &receipt {
            receipt_bound::Receipt::Done(output) => {
                steps[index].output = Some(output.clone());
                "done"
            }
            receipt_bound::Receipt::Failed { code } => {
                steps[index].error_code = Some(code.clone());
                "failed"
            }
        }
        .into();
        receipt_bound::record(tx, &step, receipt).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_evidence_requires_the_exact_managed_file_metadata() {
        let spec =
            json!({"expect": {"state": "present", "type": "file", "uid": 0, "execute": true}});
        assert!(evidence(
            &spec,
            r#"{"state":"present","type":"file","uid":0,"mode":"0755"}"#
        ));
        assert!(!evidence(
            &spec,
            r#"{"state":"present","type":"file","uid":0,"mode":"0644"}"#
        ));
        assert!(!evidence(
            &spec,
            r#"{"state":"present","type":"symlink","uid":0,"mode":"0777"}"#
        ));
    }

    #[test]
    fn a_receipt_plan_cannot_switch_its_operation_or_fence() {
        let row = OpRow {
            id: 1,
            kind: "tool.apt_repository_remove".into(),
            input: "{}".into(),
            state: None,
            status: "running".into(),
            current_step: None,
            cancel_requested_at: None,
            lock_key: Some("node_tools:1:apt".into()),
        };
        let mut state = json!({"swamp_run_id": "engine-1", "engine": {"owner": "rust", "receipt_plan": {
            "kind": row.kind, "fence": "node_tools:1:apt"
        }}});
        assert!(plan(&row, &state).is_ok());
        state["engine"]["receipt_plan"]["fence"] = json!("node_tools:2:apt");
        assert!(plan(&row, &state).is_err());
        state["engine"]["receipt_plan"]["fence"] = json!("node_tools:1:apt");
        state["swamp_run_id"] = json!("engine-2");
        assert!(plan(&row, &state).is_err());
    }
}
