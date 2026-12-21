//! A macOS runner target for tasks: its configuration (`task_runner` on a Project, `runner` on a task), its admission at
//! `task:start`, the typed `vm_template` order `tasks.provision` sends, and the clean failure of a refused start.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::action;
use serde_json::{Value, json};

use super::{T, code, command, create, lifecycle_done, provisions, ready, reserved, show, update};
use crate::api::tests::{TestState, admission_signals_settled, call, task_settled};
use crate::bus::{Bus, fake::Agent};
use crate::db::{self, conn as cdb};

pub(super) const MAC: &str = "nick";

/// What a macOS host answers for a VM it made and checked out: its clone, NAT address, checkout and Conn environment.
pub(super) fn vm_made(params: &Value) -> Value {
    json!({
        "container": format!("vm-{}", params["instance_id"]),
        "address": "192.168.64.5",
        "branch": params["branch"],
        "commit": "0123456789abcdef0123456789abcdef01234567",
        "conn": {"environment_id": format!("env-{}", params["instance_id"])},
    })
}

fn answering(state: &mut crate::AppState) {
    let agent = Agent::new(|kind, params| match kind {
        action::INSTANCE_CREATE => Ok(vm_made(params)),
        _ => Ok(json!({})),
    });
    state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
}

fn mac_app() -> Application {
    crate::app::testing_with(answering)
}

/// A Gateway whose macOS node has room for one VM: its Conn port and its Remote Control port.
fn one_port_app() -> Application {
    crate::app::testing_with(|state| {
        answering(state);
        state.conn_ports = (3800, 3801);
    })
}

/// A node with no role, of `platform`, reachable at a private address, online when `online`.
pub(super) async fn node(s: &TestState, name: &str, platform: &str, online: bool) {
    db::insert_node(name, "10.44.0.20", &[], Utc::now())
        .await
        .unwrap();
    db::node_settings::set_platform(name, platform)
        .await
        .unwrap();
    db::record_seal_key(name, &s.bus.agent().unwrap().seal_key(name))
        .await
        .unwrap();
    if online {
        crate::presence::test_seen(name, "0.1.0", Utc::now())
            .await
            .unwrap();
    }
}

/// Gives the test Project the default branch a macOS VM's checkout branches from.
pub(super) async fn branch_from_main() {
    db::sql("UPDATE projects SET default_branch = 'main' WHERE slug = 'shop'")
        .unwrap()
        .statement()
        .await
        .unwrap();
}

pub(super) async fn set_project_runner(s: &TestState, runner: Value) -> (StatusCode, Value) {
    call(
        s,
        Method::PATCH,
        "/api/v1/projects/shop",
        Some(json!({"task_runner": runner})),
    )
    .await
}

pub(super) fn runner(node: &str, template: &str) -> Value {
    json!({"node": node, "vm_template": template})
}

pub(super) async fn todo(s: &TestState, project: i64, extra: Value) -> Value {
    let mut body = json!({
        "project_id": project, "title": "Fix", "status": "todo", "brief": super::READY,
        "deliverables": command(),
    });
    body.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    super::create_unqueued(s, body).await
}

pub(super) async fn start(s: &TestState, task: &Value) -> (StatusCode, Value) {
    call(s, Method::POST, &format!("{T}/{}/start", task["id"]), None).await
}

pub(super) async fn count(sql: &'static str) -> i64 {
    db::sql(sql)
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

/// Waits until the macOS node received `n` `instance.create` orders.
pub(super) async fn created(s: &TestState, n: usize) {
    for _ in 0..500 {
        if creates(s).len() >= n {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!(
        "the macOS node got {} of {n} instance.create orders",
        creates(s).len()
    );
}

/// The `instance.create` orders the macOS node received.
pub(super) fn creates(s: &TestState) -> Vec<crate::bus::fake::Run> {
    s.bus
        .agent()
        .unwrap()
        .runs()
        .into_iter()
        .filter(|run| run.kind == action::INSTANCE_CREATE)
        .collect()
}

#[laravel::test(app = mac_app)]
async fn tasks_runner_configuration_is_checked_when_it_is_set(app: Application) {
    let (s, project) = ready(&app).await;
    node(&s, MAC, "macos", true).await;
    node(&s, "dev", "linux", true).await;

    // A Project without a runner shows none, and so does an existing task.
    let (_, shown) = call(&s, Method::GET, "/api/v1/projects/shop", None).await;
    assert_eq!(shown["data"]["task_runner"], Value::Null);
    let before = todo(&s, project, json!({})).await;
    assert_eq!(before["runner"], Value::Null);

    for (bad, expected, node_detail) in [
        (
            runner("ghost", "mac-base"),
            "validation.failed",
            Some("ghost"),
        ),
        (runner("dev", "mac-base"), "validation.failed", Some("dev")),
        (runner(MAC, ".."), "validation.failed", None),
        (runner(MAC, "."), "validation.failed", None),
        (runner(MAC, "a/b"), "validation.failed", None),
        (runner(MAC, "-foo"), "validation.failed", None),
        (runner(MAC, "--help"), "validation.failed", None),
        (runner(MAC, ""), "validation.failed", None),
        (runner(MAC, &"a".repeat(65)), "validation.failed", None),
        (json!({"node": MAC}), "validation.failed", None),
        (json!("nick"), "validation.failed", None),
        (
            json!({"node": MAC, "vm_template": "mac-base", "command": "rm -rf /"}),
            "validation.failed",
            None,
        ),
    ] {
        let (status, body) = set_project_runner(&s, bad.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
        assert_eq!(code(&body), expected, "{bad}");
        assert_eq!(
            body["error"]["details"]["node"].as_str(),
            node_detail,
            "{bad}: {body}"
        );
        let (status, body) = create(
            &s,
            json!({"project_id": project, "title": "Fix", "brief": "x", "runner": bad}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
        assert_eq!(code(&body), expected, "{bad}");
    }
    assert_eq!(count("SELECT COUNT(*) FROM tasks").await, 1);

    // A valid runner is stored, shown, inherited by tasks and replaced by a task's own.
    let (status, body) = set_project_runner(&s, runner(MAC, "mac-base")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["task_runner"], runner(MAC, "mac-base"));
    assert_eq!(
        show(&s, &before["id"]).await["runner"],
        runner(MAC, "mac-base")
    );
    let own = todo(&s, project, json!({"runner": runner(MAC, "mac-other")})).await;
    assert_eq!(own["runner"], runner(MAC, "mac-other"));
    let (status, body) = update(&s, &own["id"], json!({"runner": runner("dev", "mac-base")})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = update(&s, &own["id"], json!({"runner": null})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["runner"], runner(MAC, "mac-base"));

    // null clears the Project's runner: its tasks run on Linux Instances again.
    let (status, body) = set_project_runner(&s, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["task_runner"], Value::Null);
    assert_eq!(show(&s, &before["id"]).await["runner"], Value::Null);
}

async fn placement(s: &TestState, changes: Value) -> (StatusCode, Value) {
    call(s, Method::PATCH, "/api/v1/projects/shop", Some(changes)).await
}

#[laravel::test(app = mac_app)]
async fn tasks_runner_declared_mac_requires_a_project_runner_even_with_an_override(
    app: Application,
) {
    let (s, project) = ready(&app).await;
    branch_from_main().await;
    node(&s, MAC, "macos", true).await;
    let mac = runner(MAC, "base");
    for invalid in [
        json!("mac_runner"),
        json!("mac"),
        json!(false),
        json!({"web_lab": null}),
    ] {
        let (status, body) = placement(&s, json!({"task_execution": invalid})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(code(&body), "validation.failed");
    }
    let (status, body) =
        placement(&s, json!({"task_execution":"mac_runner","task_runner":mac})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["task_execution"], "mac_runner");
    let (status, body) = set_project_runner(&s, Value::Null).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let inherited = todo(&s, project, json!({})).await;
    assert_eq!(inherited["runner"], mac);
    let own = todo(&s, project, json!({"runner":mac})).await;
    // Simulate a missing configuration after the update. Even a task override cannot repair it.
    db::sql("DELETE FROM task_project_runners")
        .unwrap()
        .statement()
        .await
        .unwrap();
    for task in [inherited, own] {
        assert_eq!(
            show(&s, &task["id"]).await["hub"]["available_actions"],
            json!(["cancel"])
        );
        let (status, body) = start(&s, &task).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(code(&body), "validation.failed");
        assert_eq!(reserved(&task["id"]).await, None);
    }
    assert!(creates(&s).is_empty());
}

#[laravel::test(app = mac_app)]
async fn tasks_runner_web_lab_ignores_stored_mac_and_rejects_overrides(app: Application) {
    let (s, project) = ready(&app).await;
    node(&s, MAC, "macos", true).await;
    let mac = runner(MAC, "base");
    let own = todo(&s, project, json!({"runner":mac})).await;
    let inherited = todo(&s, project, json!({})).await;
    assert_eq!(set_project_runner(&s, mac.clone()).await.0, StatusCode::OK);
    let (status, body) = placement(&s, json!({"task_execution":"web_lab"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["task_execution"], "web_lab");
    assert_eq!(body["data"]["task_runner"], mac);
    let shown = show(&s, &inherited["id"]).await;
    assert_eq!(shown["runner"], Value::Null);
    assert!(
        shown["hub"]["available_actions"]
            .as_array()
            .unwrap()
            .contains(&json!("start"))
    );
    assert_eq!(
        show(&s, &own["id"]).await["hub"]["available_actions"],
        json!(["cancel"])
    );
    for (status, body) in [
        placement(&s, json!({"task_execution":"web_lab","task_runner":mac})).await,
        set_project_runner(&s, mac.clone()).await,
        create(
            &s,
            json!({"project_id":project,"title":"Fix","brief":"x","runner":mac}),
        )
        .await,
        update(&s, &inherited["id"], json!({"runner":mac})).await,
        start(&s, &own).await,
    ] {
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(code(&body), "validation.failed");
    }
    assert_eq!(reserved(&own["id"]).await, None);
    let (status, body) = update(&s, &own["id"], json!({"runner":null})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["runner"], Value::Null);
    let (status, body) = placement(&s, json!({"task_execution":null})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"].get("task_execution"), Some(&Value::Null));
    assert_eq!(show(&s, &inherited["id"]).await["runner"], mac);
}

#[laravel::test(app = mac_app)]
async fn tasks_runner_start_refuses_an_unavailable_node_without_reserving(app: Application) {
    let (s, project) = ready(&app).await;
    branch_from_main().await;
    node(&s, MAC, "macos", true).await;
    let (status, body) = set_project_runner(&s, runner(MAC, "mac-base")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task = todo(&s, project, json!({})).await;

    let (status, body) = placement(&s, json!({"task_execution":"mac_runner"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The node went offline after it was configured.
    s.presence.forget(MAC);
    assert_eq!(
        show(&s, &task["id"]).await["hub"]["available_actions"],
        json!(["cancel"])
    );
    let (status, body) = start(&s, &task).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(code(&body), "node.unavailable");

    // POST checks the declared runner even before a new task's first brief approval.
    let mut draft = json!({
        "project_id": project, "title": "Fix", "brief": super::READY, "deliverables": command(),
        "status": "todo",
    });
    let (status, body) = call(&s, Method::POST, T, Some(draft.clone())).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(code(&body), "node.unavailable");
    assert_eq!(count("SELECT COUNT(*) FROM tasks").await, 1);
    draft["status"] = json!("backlog");
    let (status, body) = create(&s, draft).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = &body["data"]["id"];
    super::approve(&s, id).await;
    assert_eq!(
        show(&s, id).await["hub"]["available_actions"],
        json!(["cancel"])
    );
    let (status, body) = update(&s, id, json!({"status":"todo"})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(code(&body), "node.unavailable");
    assert_eq!(show(&s, id).await["status"], "backlog");
    assert_eq!(reserved(id).await, None);

    // It came back as a Linux node, then it was removed from the Gateway.
    crate::presence::test_seen(MAC, "0.1.0", Utc::now())
        .await
        .unwrap();
    db::node_settings::set_platform(MAC, "linux").await.unwrap();
    let (status, body) = start(&s, &task).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(code(&body), "validation.failed");
    assert_eq!(body["error"]["details"]["node"], MAC);
    db::sql("UPDATE task_project_runners SET node = 'ghost'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let (status, body) = start(&s, &task).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(code(&body), "validation.failed");

    // Each refusal came before the reservation: nothing was reserved, started or sent.
    assert_eq!(reserved(&task["id"]).await, None);
    assert_eq!(provisions().await, 0);
    assert!(creates(&s).is_empty());
    let shown = show(&s, &task["id"]).await;
    assert_eq!(shown["status"], "todo");
    assert_eq!(shown["start_waiting"], Value::Null);
}

#[laravel::test(app = one_port_app)]
async fn tasks_runner_core_refusal_fails_provisioning_and_releases_the_reservation(
    app: Application,
) {
    let (s, project) = ready(&app).await;
    branch_from_main().await;
    node(&s, MAC, "macos", true).await;
    let (status, body) = set_project_runner(&s, runner(MAC, "mac-base")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The node's first port is another Instance's, so the VM finds a Conn port but no Remote Control port, and core
    // refuses the copy after the start was admitted.
    let other = orbit_gateway_test_support::instance_on(MAC, "blog", "laravel-app", "active").await;
    cdb::reserve(other, MAC, "10.44.0.20", s.conn_ports, Utc::now())
        .await
        .unwrap()
        .unwrap();
    let task = todo(&s, project, json!({})).await;

    let (status, body) = start(&s, &task).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = lifecycle_done(&app, &body["data"], "tasks.provision").await;
    assert_eq!(
        done.status,
        orbit_extension::OperationStatus::Failed,
        "{done:?}"
    );
    let record = db::get_operation(done.id).await.unwrap().unwrap();
    assert_eq!(record.error_code.as_deref(), Some("conn.port_unavailable"));

    // No retry, no wait and no orphan: the reservation, the request and any Instance are gone.
    assert_eq!(provisions().await, 1);
    assert_eq!(reserved(&task["id"]).await, None);
    assert!(creates(&s).is_empty());
    let shown = show(&s, &task["id"]).await;
    assert_eq!(shown["status"], "todo");
    assert_eq!(shown["instance_id"], Value::Null);
    assert_eq!(shown["start_waiting"], Value::Null);
    assert_eq!(shown["needs_attention"], false);
    assert_eq!(
        count("SELECT COUNT(*) FROM instances WHERE name LIKE 'task-%'").await,
        0
    );
    // The task can be reconfigured, and once the port frees, moving it to todo again starts it on a new reservation.
    let (status, body) = update(&s, &task["id"], json!({"status": "backlog"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    db::sql("DELETE FROM conn_environments WHERE instance_id = ?1")
        .unwrap()
        .bind(other)
        .statement()
        .await
        .unwrap();
    let (status, body) = update(&s, &task["id"], json!({"status": "todo"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    created(&s, 1).await;
}

#[laravel::test(app = mac_app)]
async fn tasks_runner_provisioning_sends_the_typed_template_to_the_macos_node(app: Application) {
    let (s, project) = ready(&app).await;
    branch_from_main().await;
    // The macOS node has no role, and the Project has no Linux default, node or seed.
    node(&s, MAC, "macos", true).await;
    assert_eq!(count("SELECT COUNT(*) FROM instances").await, 0);
    let (status, body) = set_project_runner(&s, runner(MAC, "mac-base")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let inherits = todo(&s, project, json!({})).await;
    let own = todo(&s, project, json!({"runner": runner(MAC, "mac-other")})).await;

    for task in [&inherits, &own] {
        let (status, body) = start(&s, task).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    }
    // What follows the copy (the model guard, the implementer's turn) is not this test's concern; the copy is.
    created(&s, 2).await;

    let orders = creates(&s);
    assert_eq!(orders.len(), 2, "{orders:?}");
    // Each task's order names the template its own runner or its Project's selects, and its reserved name.
    for (task, template) in [(&inherits, "mac-base"), (&own, "mac-other")] {
        let name = reserved(&task["id"]).await.unwrap();
        assert!(name.starts_with("task-"), "{name}");
        let order = orders
            .iter()
            .find(|order| order.params["instance_name"] == name.as_str())
            .unwrap_or_else(|| panic!("no order for {name}: {orders:?}"));
        assert_eq!(order.node, MAC);
        assert_eq!(order.params["vm_template"], json!({"name": template}));
        assert!(order.params.get("source").is_none(), "{}", order.params);
        assert_eq!(
            order.params["repository_url"],
            "https://github.com/acme/shop.git"
        );
        assert_eq!(order.params["base_branch"], "main");
        assert_eq!(order.params["branch"], name.as_str());
        assert!(
            order.params["agent_home_files"]
                .as_array()
                .is_some_and(|files| !files.is_empty()),
            "the receipt files still reach the guest"
        );
        let instance = db::instances::by_name(project, &name)
            .await
            .unwrap()
            .expect("the reserved name is an Instance of the Project");
        assert_eq!(instance.node, MAC);
        assert_eq!(instance.source_instance_id, None);
        assert!(db::instances::restricted_guest(instance.id).await.unwrap());
        assert_eq!(
            db::instances::vm_template(instance.id)
                .await
                .unwrap()
                .as_deref(),
            Some(template)
        );
    }
}

async fn blocked_mac_start(app: &Application) -> (TestState, Value) {
    let (s, project) = ready(app).await;
    branch_from_main().await;
    node(&s, MAC, "macos", true).await;
    let mac = runner(MAC, "base");
    let (status, body) =
        placement(&s, json!({"task_execution":"mac_runner","task_runner":mac})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let blocker = super::backlog_task(&s, project).await;
    let (status, body) = create(
        &s,
        json!({
            "project_id": project, "title": "Blocked", "status": "todo", "brief": super::READY,
            "deliverables": command(), "runner": mac, "blocked_by": [blocker],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = &body["data"]["id"];
    crate::extensions::settle_background().await;
    task_settled(app, id).await;
    assert_eq!(show(&s, id).await["start_waiting"]["code"], "tasks.blocked");
    assert!(reserved(id).await.is_some());
    assert_eq!(
        count("SELECT COUNT(*) FROM task_instances WHERE host IS NOT NULL").await,
        0
    );

    (s, id.clone())
}

async fn assert_blocked_start_refused(app: &Application, s: &TestState, id: &Value) {
    let (status, body) = update(s, id, json!({"blocked_by": []})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    crate::extensions::settle_background().await;
    task_settled(app, id).await;
    let shown = show(s, id).await;
    assert!(shown["start_waiting"].is_null(), "{shown}");
    assert_eq!(shown["attention"]["reason"], "start_failed");
    assert!(creates(s).is_empty());
    assert_eq!(reserved(id).await, None);
    let (status, body) = update(s, id, json!({"runner": null})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The response can still show the inherited Project runner after the override is cleared.
    assert_eq!(
        count("SELECT COUNT(*) FROM tasks WHERE runner_node IS NOT NULL").await,
        0
    );
}

#[laravel::test(app = mac_app)]
async fn tasks_runner_web_lab_releases_a_blocked_start_after_a_policy_change(app: Application) {
    let (s, id) = blocked_mac_start(&app).await;
    let (status, body) = placement(&s, json!({"task_execution":"web_lab"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_blocked_start_refused(&app, &s, &id).await;
}

#[laravel::test(app = mac_app)]
async fn tasks_runner_releases_a_blocked_start_when_the_required_node_disappears(app: Application) {
    let (s, id) = blocked_mac_start(&app).await;
    db::sql("DELETE FROM nodes WHERE name = ?1")
        .unwrap()
        .bind(MAC)
        .statement()
        .await
        .unwrap();
    assert_blocked_start_refused(&app, &s, &id).await;
}

#[laravel::test(app = mac_app)]
async fn tasks_runner_web_lab_releases_obsolete_mac_queue_reservations(app: Application) {
    let s = super::state(&app).await;
    let (default, project) = super::waiting_fixture(&s, "shop", 81200).await;
    db::set_nats_key("dev", "nats-dev").await.unwrap();
    db::record_seal_key("dev", &s.bus.agent().unwrap().seal_key("dev"))
        .await
        .unwrap();
    crate::presence::test_seen("dev", "0.1.0", Utc::now())
        .await
        .unwrap();
    node(&s, MAC, "macos", true).await;
    let mac = runner(MAC, "base");
    let (status, body) =
        placement(&s, json!({"task_execution":"mac_runner","task_runner":mac})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let settings = format!("/api/v1/nodes/{MAC}/settings");
    let (status, body) = call(
        &s,
        Method::PATCH,
        &settings,
        Some(json!({"max_concurrent_vms":1})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let holder = super::todo_task(&s, project).await;
    super::wake_bind_on(MAC, project, &holder, "running", "active", "awake").await;
    db::sql("UPDATE task_instances SET host = ?1, slot_taken_at = ?2 WHERE task_id = ?3")
        .unwrap()
        .bind(MAC)
        .bind(Utc::now().to_rfc3339())
        .bind(holder.as_i64().unwrap())
        .statement()
        .await
        .unwrap();

    let own = todo(&s, project, json!({"runner":mac})).await;
    let inherited = todo(&s, project, json!({})).await;
    for task in [&own, &inherited] {
        let result = super::start_task(&app, &s, &task["id"], None).await;
        assert_eq!(
            result["waiting"]["code"],
            orbit_proto::instance::INSTANCE_VM_LIMIT_REACHED
        );
    }
    let name = reserved(&inherited["id"]).await.unwrap();
    let (status, body) = placement(&s, json!({"task_execution":"web_lab"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Only one slot opens. The conflicting override must return it and wake the next start.
    let (status, body) = call(
        &s,
        Method::PATCH,
        &settings,
        Some(json!({"max_concurrent_vms":2})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    crate::extensions::settle_background().await;
    task_settled(&app, &own["id"]).await;
    assert_eq!(reserved(&own["id"]).await, None);
    assert_eq!(
        show(&s, &own["id"]).await["attention"]["reason"],
        "start_failed"
    );
    let (status, body) = update(&s, &own["id"], json!({"runner":null})).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    created(&s, 1).await;
    let copy = db::instances::by_name(project, &name)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(copy.node, "dev");
    assert_eq!(copy.source_instance_id, Some(default));
    assert_eq!(count("SELECT COUNT(*) FROM task_instances WHERE host IS NOT NULL OR slot_taken_at IS NOT NULL OR queued_at IS NOT NULL").await, 1);
    assert_eq!(show(&s, &inherited["id"]).await["runner"], Value::Null);
}

#[laravel::test(app = mac_app)]
async fn tasks_runner_bound_instances_keep_their_placement_across_policy_changes(app: Application) {
    let (s, project) = ready(&app).await;
    node(&s, MAC, "macos", true).await;
    node(&s, "dev", "linux", true).await;
    let linux = todo(&s, project, json!({})).await;
    let linux_id =
        super::wake_bind_on("dev", project, &linux["id"], "running", "active", "awake").await;
    let mac = runner(MAC, "base");
    let (status, body) =
        placement(&s, json!({"task_execution":"mac_runner","task_runner":mac})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let shown = show(&s, &linux["id"]).await;
    assert_eq!(shown["instance_id"], linux_id);
    assert_eq!(shown["runner"], Value::Null);

    let task = todo(&s, project, json!({"runner":mac})).await;
    let vm = super::wake_bind_on(MAC, project, &task["id"], "running", "active", "awake").await;
    db::instances::set_vm_template(vm, "actual").await.unwrap();
    let (status, body) =
        placement(&s, json!({"task_execution":"web_lab","task_runner":null})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let shown = show(&s, &task["id"]).await;
    assert_eq!(shown["instance_id"], vm);
    assert_eq!(shown["runner"], runner(MAC, "actual"));
    assert!(
        shown["hub"]["available_actions"]
            .as_array()
            .unwrap()
            .contains(&json!("start"))
    );
    let (status, body) = start(&s, &task).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    lifecycle_done(&app, &body["data"], "tasks.provision").await;
    assert_eq!(show(&s, &task["id"]).await["instance_id"], vm);
    assert!(creates(&s).is_empty());
}

/// A macOS VM checks its branch out from the Project's default branch, so a start without one is refused before
/// anything is reserved.
#[laravel::test(app = mac_app)]
async fn tasks_runner_start_refuses_a_project_without_a_default_branch(app: Application) {
    let (s, project) = ready(&app).await;
    node(&s, MAC, "macos", true).await;
    let (status, body) = set_project_runner(&s, runner(MAC, "mac-base")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task = todo(&s, project, json!({})).await;

    let (status, body) = start(&s, &task).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(code(&body), "validation.failed");
    assert_eq!(body["error"]["details"]["project"], project);
    assert_eq!(reserved(&task["id"]).await, None);
    assert_eq!(provisions().await, 0);
    assert!(creates(&s).is_empty());
}

/// Entering todo refuses a runner no wait can fix (a node that is not macOS, a Project without `default_branch`), and
/// nothing is created. An offline macOS node is temporary: the task enters todo, its automatic start fails at once and
/// flags `start_failed`, and `task:start` starts it once the node is back.
#[laravel::test(app = mac_app)]
async fn entering_todo_refuses_a_structural_runner_problem_and_flags_an_offline_node(
    app: Application,
) {
    let (s, project) = ready(&app).await;
    node(&s, MAC, "macos", false).await;
    let (status, body) = set_project_runner(&s, runner(MAC, "mac-base")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ready_body = json!({
        "project_id": project, "title": "Fix", "status": "todo", "brief": super::READY, "deliverables": command(),
    });

    // No default_branch: refused on create and on the move from backlog, and nothing is created or reserved. A
    // structural problem is refused before the brief review, so a create in todo answers it, not
    // `tasks.brief_review_required`.
    let (status, body) = call(&s, Method::POST, T, Some(ready_body.clone())).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(code(&body), "validation.failed");
    let mut backlog = ready_body.clone();
    backlog["status"] = json!("backlog");
    let (status, body) = create(&s, backlog).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let parked = body["data"]["id"].clone();
    let (status, body) = update(&s, &parked, json!({"status": "todo"})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(code(&body), "validation.failed");
    assert_eq!(show(&s, &parked).await["status"], "backlog");
    assert_eq!(reserved(&parked).await, None);
    assert_eq!(count("SELECT COUNT(*) FROM tasks").await, 1);

    // A runner on a node that is not macOS is refused too.
    branch_from_main().await;
    db::node_settings::set_platform(MAC, "linux").await.unwrap();
    let (status, body) = call(&s, Method::POST, T, Some(ready_body.clone())).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(code(&body), "validation.failed");
    assert_eq!(body["error"]["details"]["node"], MAC);
    assert_eq!(provisions().await, 0);

    // The macOS node offline: the task enters todo and its automatic start fails once; nothing retries it at once.
    db::node_settings::set_platform(MAC, "macos").await.unwrap();
    let (status, body) = create(&s, ready_body).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let task = body["data"].clone();
    assert_eq!(task["status"], "todo");
    let failed = super::auto_start(&app).await;
    assert_eq!(failed.status, crate::db::Status::Failed, "{failed:?}");
    super::auto_start(&app).await;
    assert_eq!(provisions().await, 1);
    let shown = show(&s, &task["id"]).await;
    assert_eq!(shown["status"], "todo");
    assert_eq!(shown["attention"]["reason"], "start_failed");
    assert_eq!(shown["start_waiting"], Value::Null);
    assert!(creates(&s).is_empty());

    // The node is back: task:start retries, and the start reaches the node.
    crate::presence::test_seen(MAC, "0.1.0", Utc::now())
        .await
        .unwrap();
    let (status, body) = start(&s, &task).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    created(&s, 1).await;
}

/// The automatic retry the start of a task waits for: its kind, attempts and node.
async fn start_retry(task: &Value) -> Option<(i64, Option<String>)> {
    let row =
        db::sql("SELECT attempts, node FROM task_retries WHERE task_id = ?1 AND kind = 'start'")
            .unwrap()
            .bind(task["id"].as_i64().unwrap())
            .select_one()
            .await
            .unwrap()?;
    Some((row.try_get(0).unwrap(), row.try_get(1).unwrap()))
}

/// An automatic start that fails because its macOS runner node is offline waits for an automatic retry against that
/// node, beside its `start_failed` flag. The node's agent coming back runs the retry at once, as one attempt: the start
/// reaches the node once.
#[laravel::test(app = mac_app)]
async fn an_offline_runner_nodes_start_retries_once_its_agent_returns(app: Application) {
    let (s, project) = ready(&app).await;
    branch_from_main().await;
    node(&s, MAC, "macos", false).await;
    let (status, body) = set_project_runner(&s, runner(MAC, "mac-base")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = create(
        &s,
        json!({
            "project_id": project, "title": "Fix", "status": "todo", "brief": super::READY,
            "deliverables": command(),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let task = body["data"].clone();
    let failed = super::auto_start(&app).await;
    assert_eq!(failed.status, crate::db::Status::Failed, "{failed:?}");
    let shown = show(&s, &task["id"]).await;
    assert_eq!(shown["attention"]["reason"], "start_failed", "{shown}");
    assert_eq!(start_retry(&task).await, Some((0, Some(MAC.to_owned()))));
    assert_eq!(provisions().await, 1);
    assert!(creates(&s).is_empty());

    assert!(
        crate::presence::test_come_online(&s, MAC, Utc::now())
            .await
            .unwrap()
    );
    admission_signals_settled(&app).await;
    created(&s, 1).await;
    assert_eq!(provisions().await, 2);
    task_settled(&app, &task["id"]).await;
    assert_eq!(creates(&s).len(), 1);
    // One attempt was spent: the retry is gone, or waits again if this test's copy then failed for another reason.
    let left = start_retry(&task).await;
    assert!(matches!(left, None | Some((1, _))), "{left:?}");
}

/// A core refusal no wait fixes (the node has no room for the VM's ports) fails an automatic start with `start_failed` and
/// records no automatic retry.
#[laravel::test(app = one_port_app)]
async fn a_core_refusal_of_an_automatic_start_records_no_retry(app: Application) {
    let (s, project) = ready(&app).await;
    branch_from_main().await;
    node(&s, MAC, "macos", true).await;
    let (status, body) = set_project_runner(&s, runner(MAC, "mac-base")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let other = orbit_gateway_test_support::instance_on(MAC, "blog", "laravel-app", "active").await;
    cdb::reserve(other, MAC, "10.44.0.20", s.conn_ports, Utc::now())
        .await
        .unwrap()
        .unwrap();
    let (status, body) = create(
        &s,
        json!({
            "project_id": project, "title": "Fix", "status": "todo", "brief": super::READY,
            "deliverables": command(),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let task = body["data"].clone();
    let failed = super::auto_start(&app).await;
    assert_eq!(failed.status, crate::db::Status::Failed, "{failed:?}");
    let shown = show(&s, &task["id"]).await;
    assert_eq!(shown["attention"]["reason"], "start_failed", "{shown}");
    assert_eq!(start_retry(&task).await, None);
    assert_eq!(count("SELECT COUNT(*) FROM task_retries").await, 0);
}

/// The Gateway's start checks each `todo` task it queues on its own: a legacy one whose runner node is gone is flagged
/// `start_failed` and keeps no reservation, and the sweep goes on to start the next.
#[laravel::test(app = mac_app)]
async fn the_gateway_start_flags_a_todo_task_whose_runner_node_is_gone_and_starts_the_rest(
    app: Application,
) {
    let (s, project) = ready(&app).await;
    branch_from_main().await;
    node(&s, MAC, "macos", true).await;
    let (status, body) = set_project_runner(&s, runner(MAC, "mac-base")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let legacy = todo(&s, project, json!({})).await;
    let healthy = todo(&s, project, json!({"runner": runner(MAC, "mac-other")})).await;
    db::sql("UPDATE task_project_runners SET node = 'ghost'")
        .unwrap()
        .statement()
        .await
        .unwrap();

    crate::extensions::reconcile_runtime("tasks").await;
    crate::extensions::settle_background().await;
    let shown = show(&s, &legacy["id"]).await;
    assert_eq!(shown["status"], "todo");
    assert_eq!(shown["attention"]["reason"], "start_failed", "{shown}");
    assert_eq!(shown["start_waiting"], Value::Null);
    assert_eq!(reserved(&legacy["id"]).await, None);
    assert!(reserved(&healthy["id"]).await.is_some());
    created(&s, 1).await;
}
