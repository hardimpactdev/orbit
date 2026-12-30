//! Exercise the real single-node converge, including the sealed bus and restart.

use super::*;
use crate::api::tests::{assert_operations_hold_none_of, finished, state};
use crate::hub_release::VERSION;
use chrono::Utc;
use orbit_proto::{ActionResult, rpc};
use uuid::Uuid;

const TEMPLATE_ID: &str = "92a3737a-98ba-4d38-b967-a167e863c568";
const PATH: &str = "/api/v1/nodes/nick/converge";

fn agent() -> Arc<Agent> {
    let running = AtomicBool::new(true);
    let stuck = AtomicBool::new(false);
    Agent::new_with_receipt(move |_, kind, params| {
        let ok = |value| ActionResult::success(Uuid::nil(), value);
        let receipt = |verified, clones: u32| {
            json!({
                "refresh":params, "verified_and_promoted":verified,
                "cleanup_confirmed":clones == 0, "running_clones":clones,
            })
        };
        let name = params["request"]["target"]["name"]
            .as_str()
            .unwrap_or_default();
        match kind {
            action::PROVIDER_TEMPLATE_INSPECT => {
                let name = params["target"]["name"].as_str().unwrap();
                if name == "old" {
                    return ok(json!({"roles":{}}));
                }
                ok(json!({
                    "refresh":{"request":params, "template_id":TEMPLATE_ID},
                    "stopped":name != "changed", "running_vms":u32::from(name == "occupied")
                }))
            }
            action::PROVIDER_TEMPLATE_REFRESH => match name {
                "fail" => ActionResult::failure_with_output(
                    Uuid::nil(),
                    ActionError::coded("native.failed", "password=synthetic-secret"),
                    receipt(false, 0),
                ),
                "clone" => ActionResult::failure_with_output(
                    Uuid::nil(),
                    ActionError::coded("provider_template.failed", "template clone failed"),
                    receipt(false, 0),
                ),
                "cancel" => ActionResult::failure_with_output(
                    Uuid::nil(),
                    rpc::cancelled(),
                    receipt(false, 1),
                ),
                "stale" => {
                    let mut stale = receipt(true, 0);
                    stale["refresh"]["request"]["target"]["recipe_revision"] = json!("previous");
                    ok(stale)
                }
                _ => ok(receipt(true, 0)),
            },
            action::PROVIDER_TEMPLATE_RECONCILE => {
                let clones = u32::from(name == "lost" && running.swap(false, Ordering::SeqCst));
                ok(receipt(name == "promoted", clones))
            }
            "operation.cancel" => ok(json!(rpc::CancelOrderReply::Signaled)),
            action::INSTANCE_CREATE => match params["vm_template"]["name"].as_str() {
                Some(name @ ("vm-fail" | "vm-stuck")) => {
                    stuck.store(name == "vm-stuck", Ordering::SeqCst);
                    ActionResult::failure(
                        Uuid::nil(),
                        ActionError::coded("instance.clone_failed", "clone failed"),
                    )
                }
                Some("vm-unverified") => ActionResult::failure(
                    Uuid::nil(),
                    ActionError::coded(
                        orbit_proto::instance::INSTANCE_VM_TEMPLATE_UNVERIFIED,
                        "refresh it first",
                    ),
                ),
                _ => ok(vm_made(params)),
            },
            action::INSTANCE_DESTROY if stuck.load(Ordering::SeqCst) => ActionResult::failure(
                Uuid::nil(),
                ActionError::coded("instance.destroy_failed", "VM still there"),
            ),
            _ => ok(json!({})),
        }
    })
}

fn template_app() -> Application {
    crate::app::testing_with(|state| {
        state.bus =
            Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent()));
    })
}

async fn setup(app: &Application) -> (TestState, i64) {
    let (s, project) = fixture(app).await;
    db::set_nats_key(MAC, "test-node").await.unwrap();
    db::record_seal_key(MAC, &s.bus.agent().unwrap().seal_key(MAC))
        .await
        .unwrap();
    opt_in(Some(true)).await;
    report(
        &s,
        MAC,
        &[
            "mac-base", "old", "changed", "occupied", "fail", "cancel", "lost", "stale",
            "promoted", "clone", "vm-fail", "vm-stuck",
        ],
    )
    .await;
    (s, project)
}

async fn request(s: &TestState, name: &str) -> (StatusCode, Value) {
    call(
        s,
        Method::POST,
        PATH,
        Some(json!({"provider_template":name})),
    )
    .await
}

async fn refresh(s: &TestState, name: &str) -> String {
    let (status, body) = request(s, name).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    body["data"]["id"].as_str().unwrap().to_owned()
}

async fn status(id: &str) -> String {
    db::sql("SELECT status FROM operations WHERE id = ?1")
        .unwrap()
        .bind(id)
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap()
}

/// Waits for the refresh's own job to take its turn.
async fn held(id: &str) {
    for _ in 0..500 {
        if status(id).await == "running" {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("refresh {id} never took its turn");
}

fn sent(s: &TestState, kind: &str) -> usize {
    let agent = s.bus.agent().unwrap();
    agent.runs().iter().filter(|r| r.kind == kind).count()
}

#[laravel::test(app = template_app)]
async fn provider_template_refuses_ineligible_and_waits_for_a_parked_task(app: Application) {
    let (s, project) = setup(&app).await;
    assert_eq!(request(&s, "missing").await.0, StatusCode::CONFLICT);
    assert_eq!(
        request(&s, "../base").await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        call(&s, Method::POST, PATH, Some(json!({"full":true})))
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    crate::presence::test_go_offline(&s, MAC, Utc::now()).await;
    assert_eq!(request(&s, "mac-base").await.0, StatusCode::CONFLICT);
    crate::presence::test_seen(MAC, "0.1.0", Utc::now())
        .await
        .unwrap();
    let task = todo(&s, project, json!({})).await;
    running(&s, &task, 901).await;
    // A busy Mac is no refusal: the refresh waits, and asking again joins the same wait.
    let (code, body) = request(&s, "mac-base").await;
    assert_eq!(code, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["status"], "queued");
    let id = body["data"]["id"].as_str().unwrap().to_owned();
    let (code, again) = request(&s, "mac-base").await;
    assert_eq!(code, StatusCode::ACCEPTED, "{again}");
    assert_eq!(again["data"]["id"], body["data"]["id"]);
    held(&id).await;
    // The parked task keeps its placement and the refresh sends nothing until it is gone.
    db::sql("UPDATE task_instances SET slot_taken_at = NULL WHERE host = (SELECT id FROM nodes WHERE name = 'nick')")
        .unwrap()
        .statement()
        .await
        .unwrap();
    crate::presence::test_seen(MAC, "0.1.0", Utc::now())
        .await
        .unwrap();
    crate::extensions::settle_background().await;
    assert_eq!(sent(&s, action::PROVIDER_TEMPLATE_INSPECT), 0);
    assert_eq!(
        count("SELECT COUNT(*) FROM task_instances WHERE host=(SELECT id FROM nodes WHERE name = 'nick') AND instance_id=901").await,
        1
    );
    db::sql("DELETE FROM task_instances WHERE host = (SELECT id FROM nodes WHERE name = 'nick')")
        .unwrap()
        .statement()
        .await
        .unwrap();
    crate::presence::test_seen(MAC, "0.1.0", Utc::now())
        .await
        .unwrap();
    assert_eq!(finished(&s, &id).await["status"], "succeeded");
    assert!(!db::has_running_node_operation(MAC).await.unwrap());
    // The Mac takes tasks again.
    let next = todo(&s, project, json!({})).await;
    assert_eq!(start(&s, &next).await.0, StatusCode::ACCEPTED);
    created(&s, 1).await;
}

async fn opt_in(task_instances: Option<bool>) {
    db::node_settings::set_settings(
        MAC,
        &orbit_proto::RoleSettings {
            task_instances,
            max_concurrent_vms: Some(1),
            ..Default::default()
        },
    )
    .await
    .unwrap();
}

#[laravel::test(app = template_app)]
async fn provider_template_refuses_a_mac_outside_the_pool_and_leaves_hinted_starts(
    app: Application,
) {
    let (s, project) = setup(&app).await;
    for task_instances in [None, Some(false)] {
        opt_in(task_instances).await;
        let (code, body) = request(&s, "mac-base").await;
        assert_eq!(code, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "node.busy");
    }
    assert_eq!(
        count("SELECT COUNT(*) FROM operations WHERE params LIKE '%provider_template%'").await,
        0
    );
    // The Project's node hint still starts its tasks there.
    let task = todo(&s, project, json!({})).await;
    assert_eq!(start(&s, &task).await.0, StatusCode::ACCEPTED);
    created(&s, 1).await;
}

#[laravel::test(app = template_app)]
async fn provider_template_wait_ends_when_the_mac_opts_out(app: Application) {
    let (s, project) = setup(&app).await;
    let [first, earlier, later] = [
        todo(&s, project, json!({})).await,
        todo(&s, project, json!({})).await,
        todo(&s, project, json!({})).await,
    ];
    running(&s, &first, 901).await;
    begin(&app, &s, &earlier).await;
    let id = refresh(&s, "mac-base").await;
    begin(&app, &s, &later).await;
    queued_at(&s, &later, 2).await;
    assert_eq!(status(&id).await, "queued");
    let (code, body) = call(
        &s,
        Method::PATCH,
        &format!("/api/v1/nodes/{MAC}/settings"),
        Some(json!({"task_instances": false})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let done = finished(&s, &id).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(sent(&s, action::PROVIDER_TEMPLATE_INSPECT), 0);
    assert_eq!(
        db::get_operation(id.parse().unwrap())
            .await
            .unwrap()
            .unwrap()
            .error_code
            .as_deref(),
        Some("provider_template.unavailable")
    );
    // The hinted starts go on in order, the later one included.
    assert_eq!(set_cap(&s, json!(2)).await.0, StatusCode::OK);
    created(&s, 1).await;
    assert_eq!(Some(ordered(&s, 0)), reserved(&earlier["id"]).await);
    cancel(&app, &s, &first).await;
    created(&s, 2).await;
    assert_eq!(Some(ordered(&s, 1)), reserved(&later["id"]).await);
}

#[laravel::test(app = template_app)]
async fn provider_template_takes_its_turn_after_earlier_and_before_later_tasks(app: Application) {
    let (s, project) = setup(&app).await;
    let [first, earlier, later] = [
        todo(&s, project, json!({})).await,
        todo(&s, project, json!({})).await,
        todo(&s, project, json!({})).await,
    ];
    running(&s, &first, 901).await;
    begin(&app, &s, &earlier).await;
    queued_at(&s, &earlier, 1).await;
    let id = refresh(&s, "mac-base").await;
    begin(&app, &s, &later).await;
    queued_at(&s, &later, 2).await;
    // While it waits the refresh holds nothing.
    assert_eq!(status(&id).await, "queued");
    assert!(!db::has_running_node_operation(MAC).await.unwrap());
    // The earlier task takes the freed slot; then the Mac is held and the later task waits.
    cancel(&app, &s, &first).await;
    created(&s, 1).await;
    assert_eq!(Some(ordered(&s, 0)), reserved(&earlier["id"]).await);
    held(&id).await;
    queued_at(&s, &later, 1).await;
    assert_eq!(creates(&s).len(), 1);
    // It waits for that task, so the Mac's own Conn Server can still get its CLIs.
    assert!(!db::has_running_node_operation(MAC).await.unwrap());
    let clis = crate::api::transaction(async || {
        crate::api::converge::admit_node(&s, MAC, Some(&[]), false).await
    })
    .await
    .unwrap();
    let converge = clis.operation.id.to_string();
    clis.start(&s);
    assert_eq!(finished(&s, &converge).await["status"], "succeeded");
    held(&id).await;
    assert_eq!(sent(&s, action::PROVIDER_TEMPLATE_INSPECT), 0);
    // A cancelled refresh frees the Mac and keeps the template untouched.
    let cancel = format!("/api/v1/operations/{id}/cancel");
    assert_eq!(
        call(&s, Method::POST, &cancel, None).await.0,
        StatusCode::ACCEPTED
    );
    assert_eq!(finished(&s, &id).await["status"], "cancelled");
    assert!(!db::has_running_node_operation(MAC).await.unwrap());
    assert_eq!(sent(&s, action::PROVIDER_TEMPLATE_REFRESH), 0);
}

#[laravel::test(app = template_app)]
async fn provider_template_only_matching_verified_receipts_succeed(app: Application) {
    let (s, _) = setup(&app).await;
    let agent = s.bus.agent().unwrap();
    for (name, reason) in [
        ("old", "its agent cannot inspect a template"),
        ("changed", "the template or its VMs changed"),
        ("occupied", "the template or its VMs changed"),
        ("stale", "its receipt does not prove this refresh"),
        ("fail", "native.failed: password=[REDACTED]"),
        ("clone", "old template: template clone failed"),
        ("mac-base", ""),
    ] {
        let id = refresh(&s, name).await;
        let done = finished(&s, &id).await;
        assert_eq!(
            done["status"],
            if name == "mac-base" {
                "succeeded"
            } else {
                "failed"
            },
            "{done}"
        );
        if name != "mac-base" {
            assert_eq!(done["error_code"], "provider_template.failed", "{done}");
            let error = done["error"].as_str().unwrap();
            assert!(error.contains(reason), "{name}: {error}");
        }
    }
    assert_operations_hold_none_of(&["synthetic-secret"]).await;
    let runs = agent.runs();
    let sent: Vec<_> = runs
        .iter()
        .filter(|r| r.kind == action::PROVIDER_TEMPLATE_REFRESH)
        .collect();
    assert_eq!(sent.len(), 4);
    for (run, name) in sent.iter().zip(["stale", "fail", "clone", "mac-base"]) {
        let op = run.order.split('.').next().unwrap();
        assert_eq!(run.node, MAC);
        assert_eq!(
            run.params,
            json!({"template_id":TEMPLATE_ID, "request":{
                "operation_id":op, "target":{"node":MAC, "name":name,
                    "recipe_revision":VERSION,
                    "provider_clis":orbit_proto::provider_cli::ApprovedSet::core().without_linux_arm64(),
                    "max_concurrent_vms":1}
            }})
        );
    }
}

#[laravel::test(app = template_app)]
async fn provider_template_cancel_waits_for_cleanup_before_queue_progress(app: Application) {
    let (s, project) = setup(&app).await;
    let agent = s.bus.agent().unwrap();
    agent.hold_kind(action::PROVIDER_TEMPLATE_REFRESH);
    agent.hold_kind(action::PROVIDER_TEMPLATE_RECONCILE);
    let id = refresh(&s, "cancel").await;
    agent.wait_for_held_receipt().await;
    let task = todo(&s, project, json!({})).await;
    begin(&app, &s, &task).await;
    queued_at(&s, &task, 1).await;
    let cancel = format!("/api/v1/operations/{id}/cancel");
    assert_eq!(
        call(&s, Method::POST, &cancel, None).await.0,
        StatusCode::ACCEPTED
    );
    let refresh = agent
        .runs()
        .into_iter()
        .find(|r| r.kind == action::PROVIDER_TEMPLATE_REFRESH)
        .unwrap();
    assert!(s.bus.release_order(&refresh.order));
    agent.wait_for_held_receipt().await;
    assert!(creates(&s).is_empty());
    assert_eq!(slots().await, 0);
    assert!(db::has_running_node_operation(MAC).await.unwrap());
    s.bus.release_held();
    assert_eq!(finished(&s, &id).await["status"], "cancelled");
    created(&s, 1).await;
    assert_eq!(slots().await, 1);
}

#[laravel::test(app = template_app)]
async fn provider_template_lost_reply_keeps_capacity_until_new_vm_readback(app: Application) {
    let (s, _) = setup(&app).await;
    let agent = s.bus.agent().unwrap();
    agent.hold_kind(action::PROVIDER_TEMPLATE_REFRESH);
    agent.hold_kind(action::PROVIDER_TEMPLATE_RECONCILE);
    let id = refresh(&s, "lost").await;
    agent.wait_for_held_receipt().await;
    let run = agent
        .runs()
        .into_iter()
        .find(|r| r.kind == action::PROVIDER_TEMPLATE_REFRESH)
        .unwrap();
    crate::presence::test_go_offline(&s, MAC, Utc::now()).await;
    assert!(s.bus.lose_order_reply(&run.order));
    assert!(db::has_running_node_operation(MAC).await.unwrap());
    crate::presence::test_seen(MAC, "0.1.0", Utc::now())
        .await
        .unwrap();
    agent.wait_for_held_receipt().await;
    let probe = agent
        .runs()
        .into_iter()
        .find(|r| r.kind == action::PROVIDER_TEMPLATE_RECONCILE)
        .unwrap();
    assert!(probe.order.starts_with(&id));
    assert_eq!(probe.params, run.params);
    assert!(s.bus.release_order(&probe.order));
    // Asking again while it runs answers the same refresh.
    assert_eq!(request(&s, "lost").await.1["data"]["id"], json!(id));
    crate::presence::test_seen(MAC, "0.1.0", Utc::now())
        .await
        .unwrap();
    agent.wait_for_held_receipt().await;
    assert!(db::has_running_node_operation(MAC).await.unwrap());
    s.bus.release_held();
    let done = finished(&s, &id).await;
    assert_eq!(done["status"], "failed");
    assert_eq!(
        done["error_code"], "provider_template.interrupted",
        "{done}"
    );
    assert!(done["error"].as_str().unwrap().contains("answer was lost"));
    assert!(!db::has_running_node_operation(MAC).await.unwrap());
}

/// A clone that failed and rolled back keeps its Instance record for a retry, but no VM.
#[laravel::test(app = template_app)]
async fn provider_template_runs_after_a_rolled_back_clone_and_the_queue_goes_on(app: Application) {
    let (s, project) = setup(&app).await;
    let failing = todo(&s, project, json!({"runner": runner(MAC, "vm-fail")})).await;
    assert_eq!(begin(&app, &s, &failing).await.status, db::Status::Failed);
    assert_eq!(
        count("SELECT COUNT(*) FROM instances i JOIN instance_vm_templates v ON v.instance_id = i.id WHERE i.status = 'failed'").await,
        1
    );
    let id = refresh(&s, "mac-base").await;
    let done = finished(&s, &id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let next = todo(&s, project, json!({})).await;
    assert_eq!(start(&s, &next).await.0, StatusCode::ACCEPTED);
    created(&s, 2).await;
}

/// A VM its rollback could not destroy may still run: nothing is sent, and the Mac is not held for it.
#[laravel::test(app = template_app)]
async fn provider_template_fails_and_frees_a_mac_with_a_leaked_vm(app: Application) {
    let (s, project) = setup(&app).await;
    let stuck = todo(&s, project, json!({"runner": runner(MAC, "vm-stuck")})).await;
    assert_eq!(
        begin(&app, &s, &stuck).await.error_code.as_deref(),
        Some(INSTANCE_ROLLBACK_DESTROY_FAILED)
    );
    let id = refresh(&s, "mac-base").await;
    let done = finished(&s, &id).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(
        done["error_code"], "provider_template.unavailable",
        "{done}"
    );
    assert_eq!(sent(&s, action::PROVIDER_TEMPLATE_INSPECT), 0);
    assert!(!db::has_running_node_operation(MAC).await.unwrap());
    // The leaked VM keeps its slot; the Mac's other slot takes the next task.
    assert_eq!(slots().await, 1);
    assert_eq!(set_cap(&s, json!(2)).await.0, StatusCode::OK);
    let next = todo(&s, project, json!({})).await;
    assert_eq!(start(&s, &next).await.0, StatusCode::ACCEPTED);
    created(&s, 2).await;
}

#[laravel::test(app = template_app)]
async fn provider_template_repeat_joins_the_wait_across_hub_builds_and_while_offline(
    app: Application,
) {
    let (s, project) = setup(&app).await;
    let busy = todo(&s, project, json!({})).await;
    running(&s, &busy, 901).await;
    let id = refresh(&s, "mac-base").await;
    held(&id).await;
    // An older Hub build asked first; since then only other packages of the recipe changed.
    db::sql("UPDATE operations SET params = json_set(params, '$.provider_template.recipe_revision', 'older-build') WHERE id = ?1")
        .unwrap()
        .bind(&id)
        .statement()
        .await
        .unwrap();
    assert_eq!(refresh(&s, "mac-base").await, id);
    crate::presence::test_go_offline(&s, MAC, Utc::now()).await;
    assert_eq!(refresh(&s, "mac-base").await, id);
    // New work still needs the Mac online.
    let (code, body) = request(&s, "clone").await;
    assert_eq!(code, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "node.busy");
    let op = db::get_operation(id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        op.input["provider_template"]["recipe_revision"],
        "older-build"
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM operations WHERE params LIKE '%provider_template%'").await,
        1
    );
    // Another CLI version is another refresh.
    db::sql("UPDATE operations SET params = json_set(params, '$.provider_template.provider_clis.codex.version', '0.0.1') WHERE id = ?1")
        .unwrap()
        .bind(&id)
        .statement()
        .await
        .unwrap();
    crate::presence::test_seen(MAC, "0.1.0", Utc::now())
        .await
        .unwrap();
    assert_ne!(refresh(&s, "mac-base").await, id);
}

#[laravel::test(app = template_app)]
async fn provider_template_lost_reply_after_promotion_succeeds(app: Application) {
    let (s, _) = setup(&app).await;
    let agent = s.bus.agent().unwrap();
    agent.hold_kind(action::PROVIDER_TEMPLATE_REFRESH);
    let id = refresh(&s, "promoted").await;
    agent.wait_for_held_receipt().await;
    let run = agent
        .runs()
        .into_iter()
        .find(|r| r.kind == action::PROVIDER_TEMPLATE_REFRESH)
        .unwrap();
    crate::presence::test_go_offline(&s, MAC, Utc::now()).await;
    assert!(s.bus.lose_order_reply(&run.order));
    crate::presence::test_seen(MAC, "0.1.0", Utc::now())
        .await
        .unwrap();
    // The readback proves the verified template was promoted and cleaned up.
    let done = finished(&s, &id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(sent(&s, action::PROVIDER_TEMPLATE_REFRESH), 1);
    assert!(!db::has_running_node_operation(MAC).await.unwrap());
}

/// The Mac's report with exactly these templates.
async fn report_templates(s: &TestState, templates: &[&str]) {
    report_verified(s, templates, None).await;
}

/// As [`report_templates`], from an agent that knows which approved set each template is verified for.
async fn report_verified(s: &TestState, templates: &[&str], clis: Option<Value>) {
    report_templates_with_running(s, templates, &[], clis).await;
}

async fn report_templates_with_running(
    s: &TestState,
    templates: &[&str],
    running_templates: &[&str],
    clis: Option<Value>,
) {
    let now = Utc::now();
    let state = serde_json::from_value(json!({
        "vm_template_clis": clis,
        "node": MAC, "observed_at": now, "roles": {}, "tools": {}, "settings": "s",
        "vm_templates": templates,
        "running_vm_templates": running_templates,
        "agent": {
            "version": "0.1.0", "started_at": now,
            "seal_key": s.bus.agent().unwrap().seal_key(MAC),
        },
    }))
    .unwrap();
    crate::presence::test_report(s, state, now).await.unwrap();
    crate::extensions::settle_background().await;
}

/// A rollout reached the templates, so from here on each needs evidence.
async fn rolled_out() {
    let mut approval = db::provider_approval::load().await.unwrap();
    approval.rolled_out = true;
    db::provider_approval::store(&approval).await.unwrap();
}

fn approved() -> String {
    orbit_proto::provider_cli::ApprovedSet::core()
        .without_linux_arm64()
        .digest()
}

/// One pass of the Hub's worker, `seconds` from now: the refreshes it requested, once they ended.
async fn rollout(
    s: &TestState,
    retries: &mut crate::provider_rollout::Retries,
    seconds: i64,
) -> Vec<Value> {
    let now = Utc::now() + chrono::TimeDelta::seconds(seconds);
    let mut done = Vec::new();
    for id in crate::provider_rollout::templates(s, retries, now)
        .await
        .unwrap()
    {
        done.push(finished(s, &id.to_string()).await);
    }
    crate::extensions::settle_background().await;
    done
}

/// The template was refreshed under set B, and the Hub went back to set A.
#[laravel::test(app = template_app)]
async fn provider_template_of_a_withdrawn_set_takes_no_task_until_it_is_refreshed(
    app: Application,
) {
    let (s, project) = setup(&app).await;
    rolled_out().await;
    report_verified(&s, &["mac-base"], Some(json!({"mac-base": "withdrawn"}))).await;
    let task = todo(&s, project, json!({})).await;
    begin(&app, &s, &task).await;
    queued_at(&s, &task, 1).await;
    let shown = show(&s, &task["id"]).await;
    assert_eq!(
        shown["start_waiting"]["message"],
        "Waiting for a refresh to give template mac-base the approved provider CLIs (place 1)."
    );

    let mut retries = Default::default();
    let done = rollout(&s, &mut retries, 0).await;
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["status"], "succeeded", "{done:?}");
    assert_eq!(sent(&s, action::PROVIDER_TEMPLATE_REFRESH), 1);
    // The ended refresh wakes the queue, but only the Mac's own report proves the disk.
    assert_eq!(sent(&s, action::INSTANCE_CREATE), 0);

    report_verified(&s, &["mac-base"], Some(json!({"mac-base": approved()}))).await;
    created(&s, 1).await;
    assert_eq!(
        creates(&s)[0].params["vm_template"],
        json!({"name": "mac-base", "provider_clis": approved()})
    );
    assert_eq!(rollout(&s, &mut retries, 7200).await, Vec::<Value>::new());
}

/// The Mac could not install the approved set and kept its old template.
#[laravel::test(app = template_app)]
async fn provider_template_failed_refresh_keeps_new_tasks_off_the_old_disk(app: Application) {
    let (s, project) = setup(&app).await;
    rolled_out().await;
    let (status, body) = set_project_runner(&s, runner(MAC, "fail")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // `fail` is cold: no refresh ever verified it.
    let clis = json!({"mac-base": approved()});
    report_verified(&s, &["fail", "mac-base"], Some(clis)).await;
    let mut retries = Default::default();
    for (seconds, requested) in [(0, 1), (60, 0), (130, 1), (240, 0)] {
        let done = rollout(&s, &mut retries, seconds).await;
        assert_eq!(done.len(), requested, "{seconds}: {done:?}");
        assert!(done.iter().all(|op| op["status"] == "failed"), "{done:?}");
    }
    let task = todo(&s, project, json!({})).await;
    begin(&app, &s, &task).await;
    queued_at(&s, &task, 1).await;
    assert_eq!(sent(&s, action::INSTANCE_CREATE), 0);

    // The Mac still takes work for its verified template.
    let own = json!({"runner": runner(MAC, "mac-base")});
    let other = todo(&s, project, own).await;
    assert_eq!(start(&s, &other).await.0, StatusCode::ACCEPTED);
    created(&s, 1).await;
    assert_eq!(creates(&s)[0].params["vm_template"]["name"], "mac-base");
    queued_at(&s, &task, 1).await;
}

/// An agent from before the evidence clones whatever template it is told to.
#[laravel::test(app = template_app)]
async fn provider_template_without_evidence_takes_no_task_once_a_rollout_reached_it(
    app: Application,
) {
    let (s, project) = setup(&app).await;
    rolled_out().await;
    report_verified(&s, &["mac-base"], None).await;
    let task = todo(&s, project, json!({})).await;
    begin(&app, &s, &task).await;
    queued_at(&s, &task, 1).await;
    assert_eq!(sent(&s, action::INSTANCE_CREATE), 0);
    // A Mac outside the pool gets no refresh, so its runner keeps using it.
    opt_in(None).await;
    report_verified(&s, &["mac-base"], None).await;
    let own = todo(&s, project, json!({"runner": runner(MAC, "mac-base")})).await;
    assert_eq!(start(&s, &own).await.0, StatusCode::ACCEPTED);
    created(&s, 1).await;
    assert_eq!(
        creates(&s)[0].params["vm_template"],
        json!({"name": "mac-base"})
    );
}

/// The template's disk changed after the report the Hub placed the task by.
#[laravel::test(app = template_app)]
async fn provider_template_the_mac_refuses_to_clone_requeues_the_task(app: Application) {
    let (s, project) = setup(&app).await;
    rolled_out().await;
    let (status, body) = set_project_runner(&s, runner(MAC, "vm-unverified")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let clis = json!({"vm-unverified": approved()});
    report_verified(&s, &["vm-unverified"], Some(clis)).await;
    let task = todo(&s, project, json!({})).await;
    begin(&app, &s, &task).await;
    queued_at(&s, &task, 1).await;
    assert_eq!(slots().await, 0);
    assert_eq!(sent(&s, action::INSTANCE_CREATE), 1);
    // The next report wakes the queue, and the refused copy gives its name to a new one.
    report_verified(&s, &["vm-unverified"], Some(json!({}))).await;
    assert_eq!(sent(&s, action::INSTANCE_CREATE), 1);
    let clis = json!({"vm-unverified": approved()});
    report_verified(&s, &["vm-unverified"], Some(clis)).await;
    created(&s, 2).await;
}

/// A queued refresh does not hold a Hub release back. Its turn comes while the release downloads or activates: it stays
/// queued, and goes on once the release settled.
#[laravel::test(app = template_app)]
async fn provider_template_takes_no_turn_during_a_hub_release(app: Application) {
    use crate::hub_release::{self, Outcome, ResultRecord, records};
    let (s, project) = setup(&app).await;
    let [busy, earlier] = [
        todo(&s, project, json!({})).await,
        todo(&s, project, json!({})).await,
    ];
    running(&s, &busy, 901).await;
    begin(&app, &s, &earlier).await;
    let id = refresh(&s, "mac-base").await;
    let (mut release, _) = records::admit(
        MAC,
        records::Admission {
            commit: &"b".repeat(40),
            previous: &"a".repeat(40),
            trigger: records::Trigger::Auto,
            restore_from: None,
        },
    )
    .await
    .unwrap();

    // Nothing else is ahead of it any more, and the Mac reports again and again.
    cancel(&app, &s, &earlier).await;
    for outcome in ["queued", "running"] {
        db::sql("UPDATE hub_releases SET outcome = ?1")
            .unwrap()
            .bind(outcome)
            .update()
            .await
            .unwrap();
        for _ in 0..5 {
            report_templates(&s, &["mac-base"]).await;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            assert_eq!(status(&id).await, "queued", "during a {outcome} release");
        }
    }
    assert!(!db::has_running_node_operation(MAC).await.unwrap());

    // The release settles and its Operation lets go, as when its job ends.
    let settled = ResultRecord {
        outcome: Outcome::Verified,
        error_code: None,
        message: None,
        snapshot: None,
    };
    hub_release::finish_hub_release(&mut release, Ok(json!(settled)))
        .await
        .unwrap();
    s.locks.release(release.id);
    held(&id).await;
}

/// The Hub is upgraded or rolled back during the wait. The refresh keeps its place and installs what the new Hub
/// approves, whether the earlier one recorded another approved set or, from before there was one, a recipe digest.
#[test]
fn provider_template_restart_keeps_the_place_and_sends_the_set_approved_now() {
    use laravel::crypt::{Cipher, Encrypter};
    let mut withdrawn = orbit_proto::provider_cli::ApprovedSet::core().without_linux_arm64();
    withdrawn.codex.version = "0.0.1".into();
    for (member, recorded) in [
        ("provider_clis", json!(withdrawn)),
        ("recipe_sha256", json!("ab".repeat(32))),
    ] {
        let (_dir, path) = crate::app::test_database();
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let agent = agent();
        let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
        let (id, earlier, later) = laravel::testing::__run(first.scope(async || {
            let (s, project) = setup(&first).await;
            let [busy, earlier, later] = [
                todo(&s, project, json!({})).await,
                todo(&s, project, json!({})).await,
                todo(&s, project, json!({})).await,
            ];
            running(&s, &busy, 901).await;
            begin(&first, &s, &earlier).await;
            let id = refresh(&s, "mac-base").await;
            begin(&first, &s, &later).await;
            queued_at(&s, &later, 2).await;
            let op = db::get_operation(id.parse().unwrap())
                .await
                .unwrap()
                .unwrap();
            let mut target = op.input["provider_template"].clone();
            target.as_object_mut().unwrap().remove("provider_clis");
            target[member] = recorded;
            target["recipe_revision"] = json!("older-build");
            db::sql("UPDATE operations SET params = ?2 WHERE id = ?1")
                .unwrap()
                .bind(&id)
                .bind(json!({"provider_template": target}).to_string())
                .statement()
                .await
                .unwrap();
            (id, earlier, later)
        }));
        let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
        laravel::testing::__run(second.scope(async || {
            let s = state(&second).await;
            crate::presence::test_seen(MAC, "0.1.0", Utc::now())
                .await
                .unwrap();
            // The agent restarted too: its first report lists no template yet.
            report_templates(&s, &[]).await;
            crate::operations::resume(&s).await.unwrap();
            crate::extensions::settle_background().await;
            // It still waits behind the earlier task, holding nothing, ahead of the later one.
            assert_eq!(status(&id).await, "queued");
            assert!(!db::has_running_node_operation(MAC).await.unwrap());
            queued_at(&s, &later, 2).await;
            assert_eq!(refresh(&s, "mac-base").await, id);
            assert_eq!(sent(&s, action::PROVIDER_TEMPLATE_INSPECT), 0);

            // The earlier task leaves the queue and the running one ends. Without the template in
            // the report the refresh takes no turn, and the later task does not overtake it.
            cancel(&second, &s, &earlier).await;
            db::sql("DELETE FROM task_instances WHERE host = (SELECT id FROM nodes WHERE name = 'nick')")
                .unwrap()
                .statement()
                .await
                .unwrap();
            for templates in [&[][..], &["mac-base"]] {
                assert_eq!(status(&id).await, "queued");
                assert_eq!(sent(&s, action::PROVIDER_TEMPLATE_INSPECT), 0);
                assert!(creates(&s).is_empty());
                report_templates(&s, templates).await;
                crate::presence::test_seen(MAC, "0.1.0", Utc::now())
                    .await
                    .unwrap();
                orbit_hub_core::extensions::vm_capacity_raised(MAC)
                    .await
                    .unwrap();
                crate::extensions::settle_background().await;
            }
            let done = finished(&s, &id).await;
            assert_eq!(done["status"], "succeeded", "{member}: {done}");
            let runs = agent.runs();
            let refreshes: Vec<_> = runs
                .iter()
                .filter(|run| run.kind == action::PROVIDER_TEMPLATE_REFRESH)
                .collect();
            assert_eq!(refreshes.len(), 1);
            let target = &refreshes[0].params["request"]["target"];
            let approved = orbit_proto::provider_cli::ApprovedSet::core().without_linux_arm64();
            assert_eq!(target["provider_clis"], json!(approved));
            assert!(target.get("recipe_sha256").is_none());
            assert_eq!(target["recipe_revision"], VERSION);
            // Only then the later task starts.
            created(&s, 1).await;
            assert_eq!(Some(ordered(&s, 0)), reserved(&later["id"]).await);
        }));
    }
}

#[test]
fn provider_template_restart_recovers_without_rebooting_or_retargeting() {
    restart_recovers(false);
}

/// A Hub from before the approved set dispatched the refresh, and the restart is its upgrade.
#[test]
fn provider_template_restart_recovers_a_refresh_recorded_before_the_approved_set() {
    restart_recovers(true);
}

/// Rewrites the open Operation and its dispatch step as that earlier Hub recorded them.
async fn record_as_before_the_approved_set(id: &str) -> Value {
    let id: Uuid = id.parse().unwrap();
    let earlier = |target: &mut Value| {
        let target = target.as_object_mut().unwrap();
        target.remove("provider_clis").unwrap();
        target.insert("recipe_sha256".into(), json!("ab".repeat(32)));
    };
    let mut input = db::get_operation(id).await.unwrap().unwrap().input;
    earlier(&mut input["provider_template"]);
    let step = "provider-template-dispatch";
    let mut dispatch = db::operation_step(id, step).await.unwrap().unwrap().result;
    earlier(&mut dispatch["request"]["target"]);
    db::sql("UPDATE operations SET params = ?2 WHERE id = ?1")
        .unwrap()
        .bind(id.to_string())
        .bind(input.to_string())
        .update()
        .await
        .unwrap();
    db::sql("UPDATE operation_steps SET result = ?3 WHERE operation = ?1 AND step = ?2")
        .unwrap()
        .bind(id.to_string())
        .bind(step)
        .bind(dispatch.to_string())
        .update()
        .await
        .unwrap();
    dispatch
}

fn restart_recovers(before_the_approved_set: bool) {
    use laravel::crypt::{Cipher, Encrypter};
    let (_dir, path) = crate::app::test_database();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = agent();
    let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let id = laravel::testing::__run(first.scope(async || {
        let (s, _) = setup(&first).await;
        agent.hold_kind(action::PROVIDER_TEMPLATE_REFRESH);
        let id = refresh(&s, "mac-base").await;
        agent.wait_for_held_receipt().await;
        id
    }));
    agent.hold(false);
    agent.drain_pending();
    agent.hold_kind(action::PROVIDER_TEMPLATE_RECONCILE);
    let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        let s = state(&second).await;
        report(&s, MAC, &["replacement"]).await;
        let recorded = if before_the_approved_set {
            Some(record_as_before_the_approved_set(&id).await)
        } else {
            None
        };
        crate::operations::resume(&s).await.unwrap();
        agent.wait_for_held_receipt().await;
        assert!(db::has_running_node_operation(MAC).await.unwrap());
        let runs = agent.runs();
        let refreshes: Vec<_> = runs
            .iter()
            .filter(|r| r.kind == action::PROVIDER_TEMPLATE_REFRESH)
            .collect();
        assert_eq!(refreshes.len(), 1);
        let probe = runs
            .iter()
            .find(|r| r.kind == action::PROVIDER_TEMPLATE_RECONCILE)
            .unwrap();
        assert_eq!(
            &probe.params,
            recorded.as_ref().unwrap_or(&refreshes[0].params)
        );
        s.bus.release_held();
        let done = finished(&s, &id).await;
        assert_eq!(done["status"], "failed");
        assert_eq!(
            done["error_code"], "provider_template.interrupted",
            "{done}"
        );
        assert!(done["error"].as_str().unwrap().contains("Hub restarted"));
        assert!(!db::has_running_node_operation(MAC).await.unwrap());
    }));
}

/// Every machine runs the approved CLIs, but the template new tasks clone does not hold them yet.
#[test]
fn provider_template_that_is_not_verified_holds_back_the_model_release() {
    use crate::provider_rollout::{Target, start, tests};
    let (models, released) = tests::unreleased_model("gpt-9-sol");
    let app = crate::app::testing_builder(|state| {
        state.bus =
            Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent()));
    })
    .with_services(move |services| {
        services.instance(models);
    })
    .create();
    laravel::testing::__run(app.scope(async || {
        let (s, _) = setup(&app).await;
        // The machine that sends the new model's message.
        db::insert_node("alpha", "10.0.0.9", &[], Utc::now()).await.unwrap();
        db::sql("UPDATE nodes SET platform = 'linux' WHERE name = 'alpha'")
            .unwrap()
            .update()
            .await
            .unwrap();
        let key = s.bus.agent().unwrap().seal_key("alpha");
        db::record_seal_key("alpha", &key).await.unwrap();
        db::conn::upsert_node_env(
            "alpha", "env-alpha", "alpha", "https://conn.test", "sealed", None, None, Utc::now(),
        )
        .await
        .unwrap();
        crate::presence::test_seen("alpha", "0.1.0", Utc::now()).await.unwrap();
        let set = orbit_proto::provider_cli::ApprovedSet::core().without_linux_arm64();
        let state = serde_json::from_value(json!({
            "node": "alpha", "observed_at": Utc::now(), "roles": {}, "tools": {}, "settings": "s",
            "provider_clis": {"approved": set.digest(), "active": set.versions(), "host": "managed"},
        }))
        .unwrap();
        s.node_states.record(state, Utc::now());
        report_verified(&s, &["mac-base"], Some(json!({"mac-base": "withdrawn"}))).await;

        let id = start(&s, Target::core()).await.unwrap().unwrap().id;
        tests::eventually("the refresh", async || {
            sent(&s, action::PROVIDER_TEMPLATE_REFRESH) == 1
        })
        .await;
        // The refresh ended well, but only the Mac's own report proves its disk.
        assert!(!released());
        // A list the Mac could not read proves nothing, and neither does a list without the template.
        report_verified(&s, &[], None).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!released());
        assert!(db::get_operation(id).await.unwrap().unwrap().status.is_open());
        report_verified(&s, &["mac-base"], Some(json!({"mac-base": approved()}))).await;
        assert_eq!(finished(&s, &id.to_string()).await["status"], "succeeded");
        assert!(released());
    }));
}

/// A template VM left running on the Mac is neither clone-ready nor refresh-eligible, and queued
/// tasks report that the template is running and must be stopped instead of blaming missing CLIs.
#[laravel::test(app = template_app)]
async fn running_vmpal_template_surfaces_running_wait_reason_and_starts_once_stopped(
    app: Application,
) {
    let (s, project) = setup(&app).await;
    rolled_out().await;
    report_templates_with_running(&s, &[], &["mac-base"], Some(json!({}))).await;

    let task = todo(&s, project, json!({})).await;
    begin(&app, &s, &task).await;
    queued_at(&s, &task, 1).await;
    let shown = show(&s, &task["id"]).await;
    assert_eq!(
        shown["start_waiting"]["message"],
        "Template mac-base is currently running and must be stopped before tasks can clone from it or refresh it (place 1)."
    );

    // Running template must not be cloned or refreshed.
    let mut retries = Default::default();
    assert_eq!(rollout(&s, &mut retries, 0).await, Vec::<Value>::new());
    assert_eq!(sent(&s, action::PROVIDER_TEMPLATE_REFRESH), 0);
    assert_eq!(sent(&s, action::INSTANCE_CREATE), 0);

    // Stopping the template moves it back into vm_templates and wakes the queued start.
    report_templates_with_running(
        &s,
        &["mac-base"],
        &[],
        Some(json!({"mac-base": approved()})),
    )
    .await;
    created(&s, 1).await;
    assert_eq!(
        creates(&s)[0].params["vm_template"],
        json!({"name": "mac-base", "provider_clis": approved()})
    );
}
