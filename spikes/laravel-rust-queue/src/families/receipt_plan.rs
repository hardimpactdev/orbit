//! Runs signed single-resource steps under the PHP-admitted Operation fence.
use serde_json::{Value, json};

use super::conn_tasks::environment_restart as restart;

use crate::{
    activity_http::gateway_db,
    engine::{self, OpRow, StepRow, WRITER, receipt_bound},
};

pub(super) enum Next {
    Step { name: String, spec: Value },
    Finish(Value),
    Fail(&'static str),
    FailObserved { code: &'static str, result: Value },
}

pub(super) type Planner = fn(&Value, &[StepRow]) -> laravel::Result<Next>;

fn plan(row: &OpRow, state: &Value) -> laravel::Result<Value> {
    let plan = state["engine"]["receipt_plan"].clone();
    let fence_bound = match plan.get("fence") {
        Some(Value::String(fence)) => row.lock_key.as_ref() == Some(fence),
        Some(Value::Null) if row.kind == "instance.deploy" && plan["dynamic"] == true => {
            row.lock_key.is_none()
                && serde_json::from_str::<Value>(&row.input).is_ok_and(|input| {
                    input["deployment"]["variant"] == "development" && input.get("origin").is_none()
                })
        }
        _ => false,
    };
    if state["engine"]["owner"] != "rust"
        || state["swamp_run_id"] != format!("engine-{}", row.id)
        || plan["kind"] != row.kind
        || !fence_bound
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
    advance_plan(id, deadline, None).await
}

pub(super) async fn advance_plan(
    id: i64,
    deadline: bool,
    planner: Option<Planner>,
) -> laravel::Result<()> {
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
            if (plan["dynamic"] == true) != planner.is_some() {
                return Err(engine::fail("engine.plan_mismatch"));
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
            apply_journal(&mut tx, id, &state, &plan, &mut steps).await?;
            if steps.is_empty() && planner.is_none() {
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
            let settled = conn_restart.then(|| restart::settled(&steps)).flatten();
            let spec = |step: &StepRow| &plan["steps"][&step.name];
            let rollback = row.kind == "instance.rollback" && !plan["intent"].is_null();
            let cleanup = |step: &StepRow| {
                if rollback && spec(step)["rollback_recovery"] == true {
                    return true;
                }
                spec(step)["cleanup_after"].as_str().is_some_and(|parent| {
                    steps
                        .iter()
                        .any(|other| other.name == parent && other.status == "done")
                }) && spec(step)["only_before"].as_str().is_none_or(|guard| {
                    steps
                        .iter()
                        .any(|other| other.name == guard && other.first_order_expires_ms.is_none())
                })
            };
            let waiting = steps.iter().find(|step| {
                step.status == "sent"
                    && (!stop || step.first_order_expires_ms.is_some() || cleanup(step) || project_script(&row.kind, step))
            });
            let next = match waiting {
                _ if settled.is_some() => None,
                Some(step)
                    if (!stop || cleanup(step) || project_script(&row.kind, step))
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
                            spec(step)["only_before"].is_null()
                        }
                }),
            };
            let work = if let Some(step) = next {
                let mut spec = spec(step).clone();
                if step.status == "pending"
                    && let Some(at) = spec["not_before_ms"].as_i64().filter(|at| *at > now)
                {
                    let at = at.min(state["engine"]["deadline_ms"].as_i64().unwrap_or(at));
                    tx.commit().await?;
                    drop(_writer);
                    return engine::schedule_deadline(id, &step.name, 0, at).await;
                }
                if spec["action"] != step.action
                    || spec["node"] != step.node_id
                    || step.target != target(&spec, step.node_id)
                    || !spec["input"].is_object()
                {
                    return Err(engine::fail("engine.order_invalid"));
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
                    let external = project_script(&row.kind, &step);
                    Some((
                        step,
                        spec,
                        conn_restart,
                        external,
                        plan["fence"].as_str().map(str::to_owned),
                    ))
                }
            } else {
                let completed = steps.iter().all(|step| {
                    matches!(step.status.as_str(), "done" | "failed")
                        || spec(step)["only_before"].is_string()
                });
                if waiting.is_none() && (stop || completed || settled.is_some()) {
                    let failed = steps.iter().find(|step| {
                        step.status == "failed" && (planner.is_none() || step.optional == 0)
                    });
                    let mut planner_error = None;
                    if let Some(planner) = planner.filter(|_| !stop || rollback) {
                        let mut input: Value = serde_json::from_str(&row.input)
                            .map_err(|_| engine::fail("engine.plan_input_invalid"))?;
                        if let Some(fields) = plan["intent"].as_object() {
                            let input = input
                                .as_object_mut()
                                .ok_or_else(|| engine::fail("engine.plan_input_invalid"))?;
                            input.extend(fields.clone());
                        }
                        if rollback && stop {
                            input["rollback_stopping"] = json!(true);
                        }
                        match planner(&input, &steps)? {
                            Next::Step { name, mut spec } => {
                                if rollback && stop {
                                    spec["rollback_recovery"] = json!(true);
                                }
                                append_step(&mut tx, &row, &mut state, &name, spec).await?;
                                tx.commit().await?;
                                continue;
                            }
                            Next::Finish(result) => state["engine"]["receipt_result"] = result,
                            Next::Fail(code) => planner_error = Some(code),
                            Next::FailObserved { code, result } => {
                                state["engine"]["receipt_result"] = result;
                                planner_error = Some(code);
                            }

                        }
                    }
                    state["engine"]["receipt_plan"]["steps"] = Value::Null;
                    if planner.is_some() {
                        state["engine"]["receipt_plan"]["intent"] = Value::Null;
                    }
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
                            else if row.cancel_requested_at.is_some() { "cancelled" }
                            else if (failed.is_some() && settled.is_none()) || planner_error.is_some() { "failed" }
                            else { "succeeded" },
                        "timed_out": timed_out,
                        "failed_step": failed.map(|step| step.name.as_str()),
                        "published": steps.iter().any(|step| step.first_order_expires_ms.is_some()),
                    });
                    if let Some(code) = planner_error {
                        state["engine"]["receipt_outcome"]["error_code"] = json!(code);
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
        let Some((step, spec, conn_restart, project_script, fence)) = work else {
            return Ok(());
        };
        if !is_read(&spec) {
            let mut input = spec["input"].clone();
            engine::put_content(step.node_id, &mut input).await?;
            if !receipt_bound::publish_plan_step(id, &step, input, fence.as_deref()).await? {
                return Ok(());
            }
        } else {
            if !read(id, &step, &spec, conn_restart, project_script).await? {
                return Ok(());
            }
        }
    }
}

fn is_read(spec: &Value) -> bool {
    spec["observe"] == true || !spec["expect"].is_null()
        || (spec["action"] == "http.probe" && spec["check_only"] == true)
}

fn target(spec: &Value, node: i64) -> String {
    spec["target"]
        .as_str()
        .map_or_else(|| node.to_string(), str::to_owned)
}

async fn append_step(
    tx: &mut laravel::db::AnyTransaction<'_>,
    row: &OpRow,
    state: &mut Value,
    name: &str,
    mut spec: Value,
) -> laravel::Result<()> {
    // Eloquent's array cast round-trips an empty plan object as an empty list.
    let plan_steps = &mut state["engine"]["receipt_plan"]["steps"];
    if plan_steps.as_array().is_some_and(Vec::is_empty) {
        *plan_steps = json!({});
    }
    let plan_steps = plan_steps.as_object_mut().ok_or_else(|| engine::fail("engine.plan_invalid"))?;
    let identity = json!({"operation": format!("{}:{name}", row.id)});
    if engine::receipt_step(&identity)?.is_none()
        || plan_steps.contains_key(name)
        || !spec["input"].is_object()
        || name.len() > 100
    {
        return Err(engine::fail("engine.plan_step_invalid"));
    }
    let action = spec["action"]
        .as_str()
        .ok_or_else(|| engine::fail("engine.plan_step_invalid"))?;
    let node = tx
        .query("select node_id from operations where id = ?")
        .bind(row.id)
        .select_one_as::<(i64,)>()
        .await?
        .map(|(node,)| node)
        .filter(|node| *node > 0)
        .ok_or_else(|| engine::fail("engine.plan_step_invalid"))?;
    let target = target(&spec, node);
    if is_read(&spec) && target != node.to_string() {
        return Err(engine::fail("engine.plan_step_invalid"));
    }
    let success = if is_read(&spec) {
        "output"
    } else {
        mutation_success(&spec)
    };
    tx.query("insert into operation_engine_steps
        (operation_id, name, node_id, action, target, after, budget_ms, resend_ms, success, optional, created_at, updated_at)
        values (?, ?, ?, ?, ?, '[]', 180000, 10000, ?, ?, ?, ?)")
        .bind(row.id).bind(name).bind(node).bind(action).bind(target).bind(success).bind(spec["optional"] == true)
        .bind(engine::now()).bind(engine::now()).statement().await?;
    spec["node"] = json!(node);
    plan_steps.insert(name.into(), spec);
    engine::change(tx, row.id, false, "state=?", vec![state.clone()]).await
}

fn project_script(kind: &str, step: &StepRow) -> bool {
    kind == "instance.deploy" && step.name == "project-script" && step.action == "instance.deploy.project_script"
}

async fn read(id: i64, step: &StepRow, spec: &Value, conn_restart: bool, project_script: bool) -> laravel::Result<bool> {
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
    let result = if project_script {
        None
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
            Ok(Some(line)) => Some(read_result(spec, &line)),
            _ => None,
        }
    };
    let mut result_recorded = result.is_some();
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
            let result = if project_script {
                let row = engine::operation(&mut tx, id).await?.ok_or_else(|| engine::fail("engine.plan_input_invalid"))?;
                let state = engine::state_of(&row);
                let bound = &state["engine"]["project_script"];
                (bound["key"] == format!("operation:{id}:project-script") && bound["step_id"] == step.id)
                    .then(|| bound["exit_code"].as_u64())
                    .flatten()
                    .filter(|code| *code <= 255)
                    .map(|code| receipt_bound::Receipt::Done(json!({"exit_code": code}).to_string()))
            } else {
                result
            };
            result_recorded = result.is_some();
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

fn read_result(spec: &Value, line: &Value) -> receipt_bound::Receipt {
    if spec["action"] == "http.probe" && spec["check_only"] == true && line["status"] == "applied" {
        return receipt_bound::Receipt::Done(String::new());
    }
    if let Some(stdout) = line["stdout"].as_str().filter(|stdout| {
        line["status"] == "output" && (spec["expect"].is_null() || evidence(spec, stdout))
    }) {
        if spec["observe"] != true {
            return receipt_bound::Receipt::Done(String::new());
        }
        if let Ok(mut value) = serde_json::from_str::<Value>(stdout) {
            if let Some(fields) = spec["observe_keys"].as_object() {
                for (field, allowed) in fields {
                    if let Some(entries) = value.get_mut(field).and_then(Value::as_object_mut) {
                        for (key, entry) in entries {
                            if !allowed
                                .as_array()
                                .is_some_and(|keys| keys.iter().any(|name| name == key.as_str()))
                            {
                                *entry = Value::Null;
                            }
                        }
                    }
                }
                return receipt_bound::Receipt::Done(value.to_string());
            }
            return receipt_bound::Receipt::Done(stdout.to_owned());
        }
    }
    receipt_bound::Receipt::Failed {
        code: "engine.evidence_mismatch".into(),
    }
}

pub(super) async fn on_receipt(node: i64, line: Value) -> laravel::Result<()> {
    on_receipt_plan(node, line, None).await
}

pub(super) async fn on_receipt_plan(
    node: i64,
    line: Value,
    planner: Option<Planner>,
) -> laravel::Result<()> {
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
        if (plan["dynamic"] == true) != planner.is_some()
            || spec["action"] != step.action
            || is_read(spec)
        {
            return Ok(());
        }
        let Some(result) = mutation_result(step, &line, &format!("{id}:{name}"), spec, &steps)
        else {
            return Ok(());
        };
        receipt_bound::record(&mut tx, step, result).await?;
        tx.commit().await?;
    }
    advance_plan(id, false, planner).await
}

fn mutation_result(
    step: &StepRow,
    line: &Value,
    identity: &str,
    spec: &Value,
    steps: &[StepRow],
) -> Option<receipt_bound::Receipt> {
    receipt_bound::result(step, line, identity, mutation_success(spec), |stdout| {
        if spec["receipt_expect"]["restart_receipt"] == true {
            restart::guard(steps)
                .is_ok_and(|guard| restart::restart_evidence(stdout, &guard["expect_invocation"]))
        } else {
            evidence(&json!({"expect": spec["receipt_expect"]}), stdout)
        }
    })
}

fn mutation_success(spec: &Value) -> &str {
    if spec["receipt_expect"].is_object() {
        "output"
    } else if spec["success"] == "done" {
        "done"
    } else {
        "applied"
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

    #[test]
    fn observed_read_is_retained_only_after_matching_evidence() {
        let line = json!({"status": "output", "stdout": r#"{"state":"present"}"#});
        let spec = json!({"observe": true, "expect": {"state": "present"}});
        assert!(matches!(read_result(&spec, &line),
            receipt_bound::Receipt::Done(value) if value == line["stdout"]));
        let bad = json!({"observe": true, "expect": {"state": "absent"}});
        assert!(matches!(
            read_result(&bad, &line),
            receipt_bound::Receipt::Failed { .. }
        ));
        let static_spec = json!({"expect": {"state": "present"}});
        assert!(matches!(read_result(&static_spec, &line),
            receipt_bound::Receipt::Done(value) if value.is_empty()));
    }

    #[test]
    fn masks_unqualified_fields_without_losing_presence_checks() {
        let line = json!({"status": "output", "stdout": r#"{"config":{"admitted":"value","unexpected":"private"}}"#});
        let spec = json!({"observe": true, "observe_keys": {"config": ["admitted"]}});
        let receipt_bound::Receipt::Done(value) = read_result(&spec, &line) else {
            panic!("expected matching read evidence");
        };
        assert_eq!(
            serde_json::from_str::<Value>(&value).unwrap(),
            json!({"config": {"admitted": "value", "unexpected": null}})
        );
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
    fn only_a_manual_host_deploy_can_bind_a_null_database_fence() {
        let mut row = OpRow {
            id: 1,
            kind: "instance.deploy".into(),
            input: json!({"deployment": {"variant": "development"}}).to_string(),
            state: None,
            status: "running".into(),
            current_step: None,
            cancel_requested_at: None,
            lock_key: None,
        };
        let mut state = json!({"swamp_run_id": "engine-1", "engine": {"owner": "rust", "receipt_plan": {
            "kind": row.kind, "fence": null, "dynamic": true
        }}});
        assert!(plan(&row, &state).is_ok());
        row.input =
            json!({"deployment": {"variant": "development"}, "origin": "automatic"}).to_string();
        assert!(plan(&row, &state).is_err());
        row.input = json!({"deployment": {"variant": "container"}}).to_string();
        assert!(plan(&row, &state).is_err());
        row.kind = "instance.rollback".into();
        state["engine"]["receipt_plan"]["kind"] = json!(row.kind);
        assert!(plan(&row, &state).is_err());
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
