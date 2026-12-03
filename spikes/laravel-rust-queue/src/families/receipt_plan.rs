//! Executes an immutable, PHP-admitted graph of signed single-resource steps.
use serde_json::{Value, json};

use super::conn_tasks::environment_restart as restart;
use super::core_ops::schedule_run;
use super::fleet::{cli_converge, conn_server_rollout, rollout};
use super::gateway::release;

use crate::{
    activity_http::gateway_db,
    engine::{self, OpRow, StepRow, WRITER, receipt_bound},
    families::node_tool::{agent_rekey, remove},
};

fn plan(row: &OpRow, state: &Value) -> laravel::Result<Value> {
    let plan = state["engine"]["receipt_plan"].clone();
    let run_matches = if let Some(run) = plan["native_run"].as_str() {
        row.kind == "instance.register"
            && uuid::Uuid::parse_str(run).is_ok()
            && state["swamp_run_id"] == run
    } else {
        state["swamp_run_id"] == format!("engine-{}", row.id)
    };
    if state["engine"]["owner"] != "rust"
        || !run_matches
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
    let exact = (spec["expect"] == true && value.is_object()) || spec["expect"].as_object().is_some_and(|fields| {
        fields.iter().all(|(key, expected)| {
            if matches!(key.as_str(), "execute" | "execute_owner") {
                let mask = if key == "execute_owner" { 0o100 } else { 0o111 };
                return expected == true
                    && value["mode"]
                        .as_str()
                        .and_then(|mode| u32::from_str_radix(mode, 8).ok())
                        .is_some_and(|mode| mode & mask != 0);
            }
            value.get(key) == Some(expected)
        })
    });
    exact
        && spec["expect_one_of"].as_object().is_none_or(|fields| {
            fields.iter().all(|(key, options)| {
                options.as_array().is_some_and(|options| {
                    value
                        .get(key)
                        .is_some_and(|current| options.contains(current))
                })
            })
        })
}

fn previous<'a>(steps: &'a [StepRow], step: &StepRow, name: &Value) -> laravel::Result<&'a str> {
    steps
        .iter()
        .find(|other| other.id < step.id && name == &other.name && other.status == "done")
        .and_then(|other| other.output.as_deref())
        .ok_or_else(|| engine::fail("engine.evidence_missing"))
}

fn prepare(spec: &Value, step: &StepRow, steps: &[StepRow]) -> laravel::Result<Option<Value>> {
    if spec["require_done"].as_array().is_some_and(|names| {
        names.iter().any(|name| !steps.iter().any(|prior| prior.id < step.id && name == &prior.name && prior.status == "done"))
    }) {
        return Ok(None);
    }
    let mut spec = spec.clone();
    let when = &spec["when"];
    if !when.is_null() {
        let output = previous(steps, step, &when["step"])?;
        let matches = if when["changed"] == true {
            output
                .parse::<u32>()
                .map_err(|_| engine::fail("engine.evidence_invalid"))?
                != 0
        } else {
            evidence(when, output)
        };
        if !matches {
            return Ok(None);
        }
    }
    let source = &spec["input_from"];
    if !source.is_null() {
        let output = previous(steps, step, &source["step"])?;
        let data = serde_json::from_str::<Value>(output)
            .map_err(|_| engine::fail("engine.evidence_invalid"))?;
        let key = source["field"]
            .as_str()
            .ok_or_else(|| engine::fail("engine.order_invalid"))?;
        let target = source["target"]
            .as_str()
            .ok_or_else(|| engine::fail("engine.order_invalid"))?
            .to_owned();
        let value = data[key]
            .as_str()
            .ok_or_else(|| engine::fail("engine.evidence_invalid"))?;
        spec["input"][target] = json!(value);
    }
    let source = &spec["expect_from"];
    if !source.is_null() {
        let output = previous(steps, step, &source["step"])?;
        let data = serde_json::from_str::<Value>(output).map_err(|_| engine::fail("engine.evidence_invalid"))?;
        let key = source["field"].as_str().ok_or_else(|| engine::fail("engine.order_invalid"))?.to_owned();
        let expected = data.get(&key).filter(|value| !value.is_null()).ok_or_else(|| engine::fail("engine.evidence_invalid"))?;
        spec["expect"][key] = expected.clone();
    }
    Ok(Some(spec))
}

fn delay_due(spec: &Value, step: &StepRow, steps: &[StepRow]) -> laravel::Result<Option<i64>> {
    let Some(prior) = spec["delay_after"].as_str() else { return Ok(None) };
    let done = steps.iter().find(|other| other.id < step.id && other.name == prior && other.status == "done")
        .and_then(|other| other.done_ms).ok_or_else(|| engine::fail("engine.evidence_missing"))?;
    let delay = spec["delay_ms"].as_i64().filter(|ms| (1..=300_000).contains(ms))
        .ok_or_else(|| engine::fail("engine.order_invalid"))?;
    Ok(Some(done.saturating_add(delay)))
}

fn cleanup_only(spec: &Value) -> bool {
    spec["cleanup_only"] == true || spec["only_before"].is_string()
}

fn skip_failed_conn_server_node(step: &StepRow, steps: &[StepRow], cleanup: bool) -> bool {
    step.status == "pending" && !cleanup
        && steps.iter().any(|other| other.node_id == step.node_id && other.status == "failed")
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
            } else if state["engine"]["start_pending"] == true {
                state["engine"]["start_pending"] = json!(false);
                engine::change(&mut tx, id, false, "state=?", vec![state.clone()]).await?;
            }
            let mut steps = engine::steps(&mut tx, id).await?;
            apply_journal(&mut tx, id, &state, &plan, &mut steps).await?;
            if steps.is_empty() {
                return Err(engine::fail("engine.steps_missing"));
            }
            let timed_out = state["engine"]["deadline_ms"]
                .as_i64()
                .is_some_and(|at| now >= at);
            let conn_rollout = row.kind == conn_server_rollout::KIND;
            let stop = timed_out
                || row.cancel_requested_at.is_some()
                || (!conn_rollout && steps.iter().any(|step| step.status == "failed" && step.optional == 0));
            let conn_restart = row.kind == restart::KIND;
            let settled = conn_restart.then(|| restart::settled(&steps)).flatten();
            let fleet_rollout = row.kind == rollout::KIND;
            let fleet_cli = row.kind == cli_converge::KIND;
            let spec = |step: &StepRow| &plan["steps"][&step.name];
            let cleanup = |step: &StepRow| {
                if let Some(switch) = spec(step)["rollback_from"].as_str() {
                    return steps.iter().any(|other| other.name == switch && other.first_order_expires_ms.is_some())
                        && spec(step)["rollback_until"].as_str().is_some_and(|verified| {
                            steps.iter().any(|other| other.name == verified && other.status != "done")
                        });
                }
                spec(step)["cleanup_after"].as_str().is_some_and(|parent| {
                    steps.iter().any(|other| {
                        other.name == parent
                            && (other.status == "done"
                                || (spec(step)["cleanup_published"] == true && other.first_order_expires_ms.is_some())
                                || (spec(step)["cleanup_after_failed_write"] == true
                                    && other.status == "failed"
                                    && other.first_order_expires_ms.is_some()))
                    })
                }) && spec(step)["only_before"].as_str().is_none_or(|guard| {
                    steps
                        .iter()
                        .any(|other| other.name == guard && other.first_order_expires_ms.is_none())
                })
            };
            let waiting = steps.iter().find(|step| {
                step.status == "sent"
                    && (!stop || step.first_order_expires_ms.is_some() || cleanup(step))
            });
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
                            !cleanup_only(spec(step)) && spec(step)["rollback_from"].is_null()
                        }
                }),
            };
            if fleet_rollout || fleet_cli {
                let ending = waiting.is_none() && stop;
                let by = if ending && timed_out {
                    Some("operation.timed_out")
                } else if ending && row.cancel_requested_at.is_some() {
                    Some("operation.cancelled")
                } else {
                    None
                };
                if fleet_rollout {
                    rollout::checkpoint(&mut tx, &row, &mut state, &steps, by).await?;
                } else {
                    cli_converge::checkpoint(&mut tx, &row, &mut state, &steps, by).await?;
                }
            }
            let work = if let Some(step) = next {
                if conn_rollout && skip_failed_conn_server_node(step, &steps, cleanup(step)) {
                    engine::step_update(&mut tx, step.id, "status='skipped', done_ms=?", vec![json!(now)]).await?;
                    tx.commit().await?;
                    continue;
                }
                if fleet_rollout && !rollout::admit_node(&mut tx, &row, step).await? {
                    tx.commit().await?;
                    continue;
                }
                let spec = spec(step);
                let power = super::core_ops::container_schedule_power_plan(&row.kind, &row.input, &state)
                    && step.name == "power-transition"
                    && row.kind.strip_prefix("instance.") == Some(step.action.as_str())
                    && row.lock_key.as_deref() == Some(format!("instance:{}", step.target).as_str())
                    && spec["target"] == step.target;
                if fleet_cli && !cli_converge::admit_node(&mut tx, &row, step, spec).await? {
                    tx.commit().await?;
                    continue;
                }
                if spec["action"] != step.action
                    || spec["node"] != step.node_id
                    || (!power && step.target != step.node_id.to_string())
                    || !spec["input"].is_object()
                {
                    return Err(engine::fail("engine.order_invalid"));
                }
                if let Some(parent) = spec["requires"].as_str() {
                    let prerequisite = steps.iter().find(|other| other.name == parent)
                        .ok_or_else(|| engine::fail("engine.steps_missing"))?;
                    if prerequisite.status != "done" {
                        engine::step_update(&mut tx, step.id,
                            "status='failed', done_ms=?, error_code='engine.prerequisite_failed'",
                            vec![json!(now)]).await?;
                        tx.commit().await?;
                        continue;
                    }
                }
                let Some(mut spec) = prepare(spec, step, &steps)? else {
                    if step.status != "pending" {
                        return Err(engine::fail("engine.order_invalid"));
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
                };
                if let Some(due) = delay_due(&spec, step, &steps)?.filter(|due| now < *due) {
                    tx.commit().await?;
                    drop(_writer);
                    return engine::schedule_deadline(id, &step.name, 0, due).await;
                }
                if spec["rollback_from"].is_string() {
                    // A normal read can still answer after cancellation. Once restoration starts, that
                    // old attempt cannot prove the switched link or the new run.
                    for abandoned in steps.iter().filter(|candidate| {
                        candidate.status == "sent" && candidate.first_order_expires_ms.is_none()
                            && plan["steps"][&candidate.name]["rollback_from"].is_null()
                    }) {
                        engine::step_update(&mut tx, abandoned.id, "status='skipped', done_ms=?", vec![json!(now)]).await?;
                    }
                }
                if row.kind == "node.remove" {
                    let Some(input) = remove::guard_input(id, step, &spec, &plan, &steps) else {
                        engine::step_update(
                            &mut tx,
                            step.id,
                            "status='failed', done_ms=?, error_code='engine.evidence_mismatch'",
                            vec![json!(now)],
                        )
                        .await?;
                        tx.commit().await?;
                        continue;
                    };
                    spec["input"] = input;
                }
                if row.kind == conn_server_rollout::KIND && step.action == "http.probe" {
                    spec["conn_server_health"] = json!(true);
                }
                if fleet_rollout || fleet_cli {
                    let prepared = if fleet_rollout {
                        rollout::prepare(&mut spec, step, &steps)
                    } else {
                        cli_converge::prepare(&mut spec, step, &steps)
                    };
                    match prepared {
                        Some(true) => {}
                        Some(false) => {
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
                        None => {
                            engine::step_update(
                                &mut tx,
                                step.id,
                                "status='failed', done_ms=?, error_code='engine.evidence_mismatch'",
                                vec![json!(now)],
                            )
                            .await?;
                            tx.commit().await?;
                            continue;
                        }
                    }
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
                    let schedule_probe = (row.kind == schedule_run::KIND && step.action == "systemd.transient.exec.read").then_some((
                        stop,
                        state["engine"]["receipt_publication"]["expires_ms"].as_i64().is_some_and(|expiry| now >= expiry),
                    ));
                    Some((
                        step,
                        spec,
                        conn_restart,
                        schedule_probe,
                        row.kind == release::KIND,
                        plan["fence"].as_str().unwrap_or_default().to_owned(),
                    ))
                }
            } else {
                let completed = steps.iter().all(|step| {
                    matches!(step.status.as_str(), "done" | "failed" | "skipped")
                        || cleanup_only(spec(step))
                        || spec(step)["rollback_from"].is_string()
                });
                if waiting.is_none() && (stop || completed || settled.is_some()) {
                    let failed = steps.iter().find(|step| {
                        step.status == "failed" && spec(step)["ignore_failure"] != true && (!fleet_rollout || step.optional == 0)
                    });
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
                    let retained_refusal = row.kind == release::KIND
                        && !stop && completed && release::refusal(&row, &steps);
                    state["engine"]["receipt_outcome"] = json!({
                        "status": if timed_out { "failed" }
                            else if row.cancel_requested_at.is_some() { "cancelled" } else if row.kind == release::KIND || (failed.is_some() && settled.is_none()) { "failed" } else { "succeeded" },
                        "retained_refusal": retained_refusal,
                        "timed_out": timed_out,
                        "failed_step": failed.map(|step| step.name.as_str()),
                        "published": steps.iter().any(|step| step.first_order_expires_ms.is_some()),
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
        let Some((step, spec, conn_restart, schedule_probe, retained_release, fence)) = work else {
            return Ok(());
        };
        if spec["expect"].is_null() {
            let mut input = spec["input"].clone();
            if spec["action"] == "file.sealed.ensure" && step.name == agent_rekey::WRITE_STEP {
                input["sealed"] = json!(agent_rekey::sealed_transfer(id).await?);
            }
            if step.name == "power-transition" && matches!(step.action.as_str(), "sleep" | "wake") {
                input = json!({"power_check": spec["power_check"], "input": input});
            }
            engine::put_content(step.node_id, &mut input).await?;
            if !receipt_bound::publish_step(id, &step, input, &fence).await? {
                return Ok(());
            }
        } else {
            if !read(id, &step, &spec, conn_restart, schedule_probe, retained_release).await? {
                return Ok(());
            }
        }
    }
}

async fn read(id: i64, step: &StepRow, spec: &Value, conn_restart: bool, schedule_probe: Option<(bool, bool)>, retained_release: bool) -> laravel::Result<bool> {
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
    let result = if conn_restart {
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
            Ok(Some(line)) if schedule_probe.is_some() => {
                let (closing, expired) = schedule_probe.unwrap_or_default();
                schedule_run::observation(line, spec, closing, expired)
            }
            Ok(Some(line)) if spec["conn_server_health"] == true && line["status"] == "output" => {
                let version = line["stdout"].as_str().and_then(conn_server_rollout::observed_version);
                Some(match version {
                    Some(version) => receipt_bound::Receipt::Done(version),
                    None => receipt_bound::Receipt::Failed { code: "conn_server.health_unreachable".into() },
                })
            }
            Ok(Some(line))
                if line["status"] == "output"
                    && line["stdout"].as_str().is_some_and(|s| {
                        if retained_release && spec["expect"].as_array().is_some_and(Vec::is_empty) {
                            release::evidence(spec, s)
                        } else {
                            evidence(spec, s)
                        }
                    }) =>
            {
                let output = if spec["capture"] == true {
                    line["stdout"].as_str().unwrap_or_default().to_owned()
                } else {
                    String::new()
                };
                Some(receipt_bound::Receipt::Done(output))
            }
            Ok(Some(line)) => Some(receipt_bound::Receipt::Failed {
                code: if step.action == "archive.member.read" && line["code"] == "archive.hash_mismatch" {
                    "conn_server.hash_mismatch"
                } else {
                    "engine.evidence_mismatch"
                }.into(),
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
    if step.name == "power-transition" && matches!(step.action.as_str(), "sleep" | "wake") {
        return receipt_bound::result(step, line, identity, "schedule-power", |_| false);
    }
    let output = spec["receipt_expect"].is_object();
    let result = receipt_bound::result(
        step,
        line,
        identity,
        if output { "output" } else { "applied" },
        |stdout| {
            if spec["fleet_rollout"] == true {
                (step.action == "systemd.unit.restart"
                    || evidence(&json!({"expect": spec["receipt_expect"]}), stdout))
                    && rollout::mutation_evidence(step, steps, stdout)
            } else if spec["receipt_expect"]["restart_receipt"] == true {
                restart::guard(steps).is_ok_and(|guard| {
                    restart::restart_evidence(stdout, &guard["expect_invocation"])
                })
            } else if step.action == "systemd.transient.exec.start" {
                schedule_run::start_evidence(stdout, &spec["input"])
            } else if step.action == "systemd.transient.exec.stop" {
                let invocation = previous(steps, step, &spec["input_from"]["step"])
                    .ok().and_then(|output| serde_json::from_str::<Value>(output).ok());
                schedule_run::stop_evidence(stdout, &spec["input"], invocation.as_ref().and_then(|value| value["invocation_id"].as_str()))
            } else {
                evidence(&json!({"expect": spec["receipt_expect"]}), stdout)
                    && (spec["download_changes"] != true || serde_json::from_str::<Value>(stdout)
                        .is_ok_and(|data| matches!(data["changes"].as_u64(), Some(0 | 1))))
            }
        },
    );
    match (step.action.as_str(), result) {
        ("systemd.transient.exec.start", Some(receipt_bound::Receipt::Failed { code })) if code == "transient.launch_unconfirmed" => {
            Some(receipt_bound::Receipt::Done(r#"{"state":"submission_unconfirmed"}"#.to_owned()))
        }
        ("systemd.transient.exec.stop", Some(receipt_bound::Receipt::Failed { code })) if code == "transient.stop_unconfirmed" => None,
        (_, result) => result,
    }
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
            receipt_bound::Receipt::Done(_) => "done",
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

    fn step(id: i64, name: &str, output: Option<&str>) -> StepRow {
        StepRow {
            id,
            name: name.into(),
            node_id: 1,
            action: String::new(),
            target: "1".into(),
            after: "[]".into(),
            status: if output.is_some() { "done" } else { "pending" }.into(),
            sends: 0,
            budget_ms: 20_000,
            resend_ms: 10_000,
            first_sent_ms: None,
            resend_at_ms: None,
            done_ms: None,
            output: output.map(str::to_owned),
            error_code: None,
            first_order_expires_ms: None,
            optional: 0,
            on_failure: 0,
            success: None,
        }
    }

    #[test]
    fn schedule_power_advances_only_on_a_matching_power_receipt() {
        let mut power = step(1, "power-transition", None);
        power.action = "sleep".into();
        power.target = "42".into();
        power.first_order_expires_ms = Some(1500);
        let mut line = json!({"status":"done", "operation":"1:power-transition", "action":"sleep",
            "target":"42", "receipt":{"sleep":"frozen"}});
        assert!(matches!(mutation_result(&power, &line, "1:power-transition", &json!({}), &[]),
            Some(receipt_bound::Receipt::Done(value)) if value == r#"{"sleep":"frozen"}"#));
        line["target"] = json!("43");
        assert!(mutation_result(&power, &line, "1:power-transition", &json!({}), &[]).is_none());
        line["target"] = json!("42");
        line["receipt"] = Value::Null;
        assert!(matches!(mutation_result(&power, &line, "1:power-transition", &json!({}), &[]),
            Some(receipt_bound::Receipt::Failed { code }) if code == "executor.sleep_receipt_missing"));
        power.action = "wake".into();
        line["action"] = json!("wake");
        assert!(matches!(mutation_result(&power, &line, "1:power-transition", &json!({}), &[]),
            Some(receipt_bound::Receipt::Done(_))));
    }

    #[test]
    fn stability_observation_waits_and_pins_the_previous_restart_count() {
        let next = step(3, "verify-stability", None);
        let mut first = step(2, "verify-active", Some(r#"{"n_restarts":2}"#));
        first.done_ms = Some(1500);
        let spec = json!({
            "delay_after": "verify-active", "delay_ms": 10000,
            "expect": {"active_state": "active"},
            "expect_from": {"step": "verify-active", "field": "n_restarts"}
        });
        assert_eq!(delay_due(&spec, &next, &[first.clone()]).unwrap(), Some(11500));
        assert!(delay_due(&spec, &next, &[]).is_err());
        let prepared = prepare(&spec, &next, &[first]).unwrap().unwrap();
        assert!(evidence(&prepared, r#"{"active_state":"active","n_restarts":2}"#));
        assert!(!evidence(&prepared, r#"{"active_state":"active","n_restarts":3}"#));
    }

    #[test]
    fn conn_server_dry_run_keeps_cleanup_and_later_nodes_after_failure() {
        let mut failed = step(1, "1-download", None);
        failed.status = "failed".into();
        let same = step(2, "1-unit", None);
        let mut later = step(3, "2-current", None);
        later.node_id = 2;
        assert!(skip_failed_conn_server_node(&same, &[failed.clone()], false));
        assert!(!skip_failed_conn_server_node(&same, &[failed.clone()], true));
        assert!(!skip_failed_conn_server_node(&later, &[failed], false));
    }

    #[test]
    fn conditional_orders_depend_on_a_settled_earlier_step() {
        let next = step(3, "reload", None);
        let changed =
            json!({"input": {"reloaded": true}, "when": {"step": "publish", "changed": true}});
        assert_eq!(
            prepare(&changed, &next, &[step(1, "publish", Some("1"))]).unwrap(),
            Some(changed.clone())
        );
        assert_eq!(
            prepare(&changed, &next, &[step(1, "publish", Some("0"))]).unwrap(),
            None
        );
        assert!(prepare(&changed, &next, &[step(1, "publish", None)]).is_err());
        assert!(prepare(&changed, &next, &[step(4, "publish", Some("1"))]).is_err());
        assert!(prepare(&changed, &next, &[step(1, "publish", Some("false"))]).is_err());

        let cached = json!({"input": {"reset_failed": true}, "when": {
            "step": "snapshot", "expect": {"active_state": "failed", "sub_state": "failed"},
        }});
        assert!(
            prepare(
                &cached,
                &next,
                &[step(
                    2,
                    "snapshot",
                    Some(r#"{"active_state":"failed","sub_state":"failed"}"#)
                )]
            )
            .unwrap()
            .is_some()
        );
        assert_eq!(
            prepare(
                &cached,
                &next,
                &[step(
                    2,
                    "snapshot",
                    Some(r#"{"active_state":"inactive","sub_state":"dead"}"#)
                )]
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn a_restart_order_inherits_the_invocation_from_the_pinned_read() {
        let restart = step(3, "restart", None);
        let spec = json!({"input": {"try_restart": true, "unit": "app.service"}, "input_from": {
            "step": "pin", "field": "invocation_id", "target": "from_invocation",
        }});
        let pinned = [step(1, "pin", Some(r#"{"invocation_id":"before"}"#))];
        let prepared = prepare(&spec, &restart, &pinned).unwrap().unwrap();
        assert_eq!(
            prepared["input"],
            json!({"try_restart": true, "unit": "app.service", "from_invocation": "before"})
        );
        assert!(prepare(&spec, &restart, &[step(1, "pin", Some("{}"))]).is_err());
    }

    #[test]
    fn state_alternatives_still_require_the_exact_fields() {
        let spec = json!({"expect": {"main_pid": 0}, "expect_one_of": {"active_state": ["inactive", "unknown"]}});
        assert!(evidence(
            &spec,
            r#"{"main_pid":0,"active_state":"unknown"}"#
        ));
        assert!(!evidence(
            &spec,
            r#"{"main_pid":1,"active_state":"unknown"}"#
        ));
        assert!(!evidence(
            &spec,
            r#"{"main_pid":0,"active_state":"failed"}"#
        ));
        assert!(!evidence(&spec, r#"{"main_pid":0}"#));
    }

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

    #[test]
    fn a_native_member_plan_requires_the_registered_parent_and_swamp_run() {
        let mut row = OpRow {
            id: 1,
            kind: "instance.register".into(),
            input: "{}".into(),
            state: None,
            status: "running".into(),
            current_step: None,
            cancel_requested_at: None,
            lock_key: Some("process:7".into()),
        };
        let run = "39cbd56b-92ee-456d-a63a-98172afeee90";
        let mut state = json!({"swamp_run_id": run, "engine": {"owner": "rust", "receipt_plan": {
            "kind": row.kind, "fence": "process:7", "native_run": run,
        }}});
        assert!(plan(&row, &state).is_ok());
        state["swamp_run_id"] = json!("engine-1");
        assert!(plan(&row, &state).is_err());
        state["swamp_run_id"] = json!(run);
        row.kind = "instance.clone".into();
        state["engine"]["receipt_plan"]["kind"] = json!(row.kind);
        assert!(plan(&row, &state).is_err());
    }
}
