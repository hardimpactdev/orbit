//! Exercise the real single-node converge, including the sealed bus and restart.

use super::*;
use crate::api::tests::{assert_operations_hold_none_of, finished, state};
use crate::gateway_release::VERSION;
use chrono::Utc;
use orbit_proto::{ActionResult, rpc};
use uuid::Uuid;

const TEMPLATE_ID: &str = "92a3737a-98ba-4d38-b967-a167e863c568";
const PATH: &str = "/api/v1/nodes/nick/converge";

fn technician() -> Arc<Agent> {
    let running = AtomicBool::new(true);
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
                ok(receipt(false, clones))
            }
            "operation.cancel" => ok(json!(rpc::CancelOrderReply::Signaled)),
            action::INSTANCE_CREATE => ok(vm_made(params)),
            _ => ok(json!({})),
        }
    })
}

fn template_app() -> Application {
    crate::app::testing_with(|state| {
        state.bus =
            Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(technician()));
    })
}

async fn setup(app: &Application) -> (TestState, i64) {
    let (s, project) = fixture(app).await;
    db::set_nats_key(MAC, "test-node").await.unwrap();
    db::record_seal_key(MAC, &s.bus.agent().unwrap().seal_key(MAC))
        .await
        .unwrap();
    db::node_settings::set_settings(
        MAC,
        &orbit_proto::RoleSettings {
            task_instances: Some(true),
            max_concurrent_vms: Some(1),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    report(
        &s,
        MAC,
        &[
            "mac-base", "old", "changed", "occupied", "fail", "cancel", "lost", "stale",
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

#[laravel::test(app = template_app)]
async fn provider_template_refuses_ineligible_busy_and_parked_before_dispatch(app: Application) {
    let (s, project) = setup(&app).await;
    let agent = s.bus.agent().unwrap();
    let before = agent.runs().len();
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
    assert_eq!(request(&s, "mac-base").await.0, StatusCode::CONFLICT);
    db::sql("UPDATE task_instances SET slot_taken_at = NULL WHERE host = 'nick'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    assert_eq!(request(&s, "mac-base").await.0, StatusCode::CONFLICT);
    assert_eq!(agent.runs().len(), before);
    assert_eq!(
        count("SELECT COUNT(*) FROM task_instances WHERE host='nick' AND instance_id=901").await,
        1
    );
}

#[laravel::test(app = template_app)]
async fn provider_template_only_matching_verified_receipts_succeed(app: Application) {
    let (s, _) = setup(&app).await;
    let agent = s.bus.agent().unwrap();
    for name in ["old", "changed", "occupied", "stale", "fail", "mac-base"] {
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
    }
    assert_operations_hold_none_of(&["synthetic-secret"]).await;
    let runs = agent.runs();
    let sent: Vec<_> = runs
        .iter()
        .filter(|r| r.kind == action::PROVIDER_TEMPLATE_REFRESH)
        .collect();
    assert_eq!(sent.len(), 3);
    for (run, name) in sent.iter().zip(["stale", "fail", "mac-base"]) {
        let op = run.order.split('.').next().unwrap();
        assert_eq!(run.node, MAC);
        assert_eq!(
            run.params,
            json!({"template_id":TEMPLATE_ID, "request":{
                "operation_id":op, "target":{"node":MAC, "name":name,
                    "recipe_revision":VERSION,
                    "provider_clis":orbit_gateway_core::converge::approved_provider_clis(),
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
    assert_eq!(request(&s, "mac-base").await.0, StatusCode::CONFLICT);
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
    assert_eq!(request(&s, "mac-base").await.0, StatusCode::CONFLICT);
    crate::presence::test_seen(MAC, "0.1.0", Utc::now())
        .await
        .unwrap();
    agent.wait_for_held_receipt().await;
    assert!(db::has_running_node_operation(MAC).await.unwrap());
    s.bus.release_held();
    assert_eq!(finished(&s, &id).await["status"], "failed");
    assert!(!db::has_running_node_operation(MAC).await.unwrap());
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
    let agent = technician();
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
        assert_eq!(finished(&s, &id).await["status"], "failed");
        assert!(!db::has_running_node_operation(MAC).await.unwrap());
    }));
}
