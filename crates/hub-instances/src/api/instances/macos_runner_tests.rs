//! A restricted clone on a macOS runner node: one `instance.create` order that carries the typed `vm_template` and no
//! `source`, admitted without an `app-dev` role or a Linux default, and refused without leaving anything behind.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_extension::{MacRunner, RestrictedClone};
use orbit_proto::{
    ActionError, action,
    instance::{AgentHomeFile, INSTANCE_ROLLBACK_DESTROY_FAILED, VmTemplate},
};
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, state};
use crate::bus::{Bus, fake::Agent};
use crate::db::{self, conn as cdb, instances as idb};

const NODE: &str = "nick";

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

/// The answer of a macOS host's `instance.create`: its VM's name, NAT address, checkout and Conn environment.
fn vm_answer() -> Value {
    json!({
        "container": "task-vm",
        "address": "192.168.64.5",
        "branch": "task-1-abc",
        "commit": COMMIT,
        "conn": {"environment_id": "env-mac"},
    })
}

/// Makes the app's macOS agent answer `instance.create` with `create` and `instance.destroy` with `destroy`.
fn answering(
    state: &mut crate::AppState,
    create: fn() -> Result<Value, ActionError>,
    destroy: fn() -> Result<Value, ActionError>,
) {
    // Room for one VM: its Conn port and its Remote Control port.
    state.conn_ports = (3800, 3801);
    let agent = Agent::new(move |kind, _| match kind {
        action::INSTANCE_CREATE => create(),
        action::INSTANCE_DESTROY => destroy(),
        _ => Ok(json!({})),
    });
    state.bus =
        std::sync::Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
}

fn removed() -> Result<Value, ActionError> {
    Ok(json!({"platform": "macos", "removed": true}))
}

fn mac_app() -> Application {
    crate::app::testing_with(|state| answering(state, || Ok(vm_answer()), removed))
}

fn mac_app_without_address() -> Application {
    crate::app::testing_with(|state| {
        answering(
            state,
            || {
                let mut answer = vm_answer();
                answer["address"] = Value::Null;
                Ok(answer)
            },
            removed,
        )
    })
}

fn mac_app_without_commit() -> Application {
    crate::app::testing_with(|state| {
        answering(
            state,
            || {
                let mut answer = vm_answer();
                answer.as_object_mut().unwrap().remove("commit");
                Ok(answer)
            },
            removed,
        )
    })
}

fn mac_app_with_short_commit() -> Application {
    crate::app::testing_with(|state| {
        answering(
            state,
            || {
                let mut answer = vm_answer();
                answer["commit"] = json!("abc1234");
                Ok(answer)
            },
            removed,
        )
    })
}

fn mac_app_whose_checkout_and_destroy_fail() -> Application {
    crate::app::testing_with(|state| {
        answering(
            state,
            || {
                Err(ActionError::from_parts(
                    "checkout failed".into(),
                    None,
                    Some("checkout".into()),
                ))
            },
            || Err(ActionError::from_parts("VM still there".into(), None, None)),
        )
    })
}

/// A macOS node with no role, online when `online`.
async fn mac_node(s: &TestState, name: &str, platform: &str, online: bool) {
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

/// A Project with a repository and no Instance at all, so no default and no seed.
async fn project() -> i64 {
    project_branching_from(Some("main")).await
}

async fn project_branching_from(default_branch: Option<&str>) -> i64 {
    let fields = db::projects::ProjectFields {
        name: "shop".into(),
        slug: "shop".into(),
        code: "SHO".into(),
        kind: "laravel-app".into(),
        repository_url: Some("https://github.com/a/shop".into()),
        repository_identity: Some("github.com/a/shop".into()),
        source_access: "github_app".into(),
        default_branch: default_branch.map(str::to_owned),
        root: Some("public".into()),
        node: None,
        instructions: None,
        mail: orbit_proto::DevelopmentMail::default(),
        php_version: Some("8.5".into()),
        bun_version: None,
    };
    db::projects::insert_project(&fields, Utc::now())
        .await
        .unwrap()
        .id
}

fn clone(project: i64, node: &str, template: &str) -> RestrictedClone {
    RestrictedClone {
        project,
        name: "task-1-abc".into(),
        files: vec![AgentHomeFile {
            path: ".config/orbit/receipt".into(),
            content: "receipt".into(),
            executable: false,
        }],
        runner: Some(MacRunner {
            node: node.into(),
            vm_template: VmTemplate {
                name: template.into(),
                provider_clis: None,
            },
        }),
        preview: false,
        elsewhere: None,
    }
}

async fn instances() -> i64 {
    db::sql("SELECT COUNT(*) FROM instances")
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

async fn reservations() -> i64 {
    db::sql("SELECT COUNT(*) FROM conn_environments")
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

#[laravel::test(app = mac_app)]
async fn a_macos_clone_sends_the_typed_template_and_no_source(app: Application) {
    let s = state(&app).await;
    mac_node(&s, NODE, "macos", true).await;
    let project = project().await;

    let (id, operation) = super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        clone(project, NODE, "mac-base"),
    )
    .await
    .unwrap();
    assert_eq!(operation.kind, "instance.create");
    assert_eq!(operation.node, NODE);
    assert_eq!(operation.input["vm_template"], json!({"name": "mac-base"}));
    assert_eq!(operation.input["instance_id"], id);
    super::tests::settle(&s, &json!({"id": operation.id.to_string()})).await;

    let runs = s.bus.agent().unwrap().runs();
    let order = runs
        .iter()
        .find(|run| run.kind == action::INSTANCE_CREATE)
        .expect("the instance.create order reached the macOS node");
    assert_eq!(order.node, NODE);
    // This Mac is outside the task pool, so no refresh keeps its template current and none is asked for.
    assert_eq!(order.params["vm_template"], json!({"name": "mac-base"}));
    assert_eq!(order.params["instance_id"], id);
    // The guest checks the branch out of the plain repository URL, from the Project's default branch.
    assert_eq!(
        order.params["repository_url"],
        "https://github.com/a/shop.git"
    );
    assert_eq!(order.params["base_branch"], "main");
    assert_eq!(order.params["branch"], "task-1-abc");
    // No GitHub App is installed in the test app, so the source token is null; the field is always sent.
    assert!(order.params.get("source_token").is_some());
    assert_eq!(order.params["source_token"], Value::Null);
    assert_eq!(
        order.params["agent_home_files"],
        json!([{"path": ".config/orbit/receipt", "content": "receipt", "executable": false}])
    );
    assert_eq!(order.params["conn"]["title"], "shop");
    assert_eq!(order.params["conn"]["port"], 3800);
    // The second port and the Hub's key, for the guest's Remote Control.
    let remote_control: orbit_proto::remote_control::CreateParam =
        serde_json::from_value(order.params["remote_control"].clone()).unwrap();
    assert_eq!(remote_control.port, 3801);
    assert_eq!(
        remote_control.public_key(),
        Some(s.nats_keys.remote_control_public_key())
    );
    // The VM clones a template: the order names no default, no seed and no checkout of its own.
    for linux_only in [
        "source",
        "seed",
        "seed_archive",
        "steps",
        "processes",
        "attachments",
        "web",
    ] {
        assert!(
            order.params.get(linux_only).is_none(),
            "a macOS order carries no {linux_only}: {}",
            order.params
        );
    }

    let instance = idb::get(id).await.unwrap().unwrap();
    assert_eq!(instance.node, NODE);
    assert_eq!(instance.status, idb::status::ACTIVE);
    assert_eq!(instance.source_instance_id, None);
    assert_eq!(instance.container.as_deref(), Some("task-vm"));
    assert_eq!(instance.address.as_deref(), Some("192.168.64.5"));
    assert_eq!(instance.branch.as_deref(), Some("task-1-abc"));
    // A successful create sends no rollback destroy.
    assert!(!runs.iter().any(|run| run.kind == action::INSTANCE_DESTROY));
    assert_eq!(
        idb::vm_template(id).await.unwrap().as_deref(),
        Some("mac-base")
    );
    assert_eq!(
        cdb::get(id).await.unwrap().unwrap().remote_control_port,
        Some(3801)
    );
    assert_eq!(
        cdb::get(id)
            .await
            .unwrap()
            .unwrap()
            .environment_id
            .as_deref(),
        Some("env-mac")
    );
}

/// The wake of a task's VM is the kind that brings its tools up to the current receipt files. A teardown's safety wake
/// names none, so it stays an ordinary wake that any agent runs.
#[laravel::test(app = mac_app)]
async fn a_task_wake_sends_the_current_files_to_a_macos_vm(app: Application) {
    let s = state(&app).await;
    mac_node(&s, NODE, "macos", true).await;
    let project = project().await;
    let (id, operation) = super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        clone(project, NODE, "mac-base"),
    )
    .await
    .unwrap();
    super::tests::settle(&s, &json!({"id": operation.id.to_string()})).await;
    let current = AgentHomeFile {
        path: ".orbit/orbit-receipt".into(),
        content: "current".into(),
        executable: true,
    };
    for files in [vec![current], Vec::new()] {
        idb::set_power(id, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        super::wake_for_task(&s, id, files.clone()).await.unwrap();
        let runs = s.bus.agent().unwrap().runs();
        let kind = if files.is_empty() {
            action::INSTANCE_WAKE
        } else {
            action::INSTANCE_WAKE_TASK
        };
        let order = runs.last().unwrap();
        assert_eq!(order.kind, kind);
        assert_eq!(order.params["conn"], true);
        assert_eq!(
            order.params.get("agent_home_files"),
            (!files.is_empty()).then(|| json!(files)).as_ref()
        );
        assert_eq!(idb::get(id).await.unwrap().unwrap().power, "awake");
    }
}

#[laravel::test(app = mac_app)]
async fn a_retried_clone_keeps_its_template(app: Application) {
    let s = state(&app).await;
    mac_node(&s, NODE, "macos", true).await;
    let project = project().await;
    let (id, operation) = super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        clone(project, NODE, "mac-base"),
    )
    .await
    .unwrap();
    super::tests::settle(&s, &json!({"id": operation.id.to_string()})).await;

    // The same placement replays the finished create; another template cannot take the Instance over.
    let (again, _) = super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        clone(project, NODE, "mac-base"),
    )
    .await
    .unwrap();
    assert_eq!(again, id);
    let refused = super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        clone(project, NODE, "mac-other"),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, "instance.placement_conflict");
    assert_eq!(instances().await, 1);
}

#[laravel::test(app = mac_app)]
async fn a_refused_macos_clone_leaves_nothing_behind(app: Application) {
    let s = state(&app).await;
    mac_node(&s, NODE, "macos", true).await;
    mac_node(&s, "dev", "linux", true).await;
    mac_node(&s, "asleep", "macos", false).await;
    let project = project().await;

    for (node, template, status, code) in [
        // A node that is not macOS, or is offline, cannot host the Instance, whatever its roles.
        (
            "dev",
            "mac-base",
            StatusCode::CONFLICT,
            "instance.host_unavailable",
        ),
        (
            "asleep",
            "mac-base",
            StatusCode::CONFLICT,
            "instance.host_unavailable",
        ),
        (
            "ghost",
            "mac-base",
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        ),
        // A template is a name, never a path.
        (
            NODE,
            "..",
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        ),
        (
            NODE,
            ".",
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        ),
        (
            NODE,
            "a/b",
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        ),
        (
            NODE,
            "-foo",
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        ),
        (
            NODE,
            "--help",
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        ),
        (
            NODE,
            "",
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        ),
        (
            NODE,
            &"a".repeat(65),
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        ),
    ] {
        let refused = super::clone_restricted(
            &s,
            idb::RestrictedGuestOwner::Task,
            clone(project, node, template),
        )
        .await
        .unwrap_err();
        assert_eq!(refused.status(), status, "{node} {template}");
        assert_eq!(refused.code, code, "{node} {template}");
        // The refusal rolled back: no Instance, no Conn port and no Operation exist.
        assert_eq!(instances().await, 0, "{node} {template}");
        assert_eq!(reservations().await, 0, "{node} {template}");
    }
    assert!(s.bus.agent().unwrap().runs().is_empty());
}

#[laravel::test(app = mac_app)]
async fn a_macos_node_without_a_free_conn_port_refuses_at_once(app: Application) {
    let s = state(&app).await;
    mac_node(&s, NODE, "macos", true).await;
    let project = project().await;
    // The node's first port is another Instance's, so the VM finds a Conn port but no Remote Control port.
    let other =
        crate::api::instances::tests::instance_on(NODE, "blog", "laravel-app", "active").await;
    cdb::reserve(other, NODE, "10.44.0.20", s.conn_ports, Utc::now())
        .await
        .unwrap()
        .unwrap();
    let before = (instances().await, reservations().await);

    let refused = super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        clone(project, NODE, "mac-base"),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    assert_eq!(refused.code, "conn.port_unavailable");
    // The Instance inserted before its port was asked for goes with the refusal.
    assert_eq!((instances().await, reservations().await), before);
    assert!(idb::by_name(project, "task-1-abc").await.unwrap().is_none());
    assert!(s.bus.agent().unwrap().runs().is_empty());
}

/// Without a runner a restricted clone is still a copy of the Project's default.
#[laravel::test(app = mac_app)]
async fn a_linux_clone_still_needs_the_default(app: Application) {
    let s = state(&app).await;
    mac_node(&s, NODE, "macos", true).await;
    let project = project().await;
    let refused = super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        RestrictedClone {
            runner: None,
            ..clone(project, NODE, "mac-base")
        },
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, "instance.default_missing");
    assert_eq!(instances().await, 0);
}

async fn operation_view(s: &TestState, id: uuid::Uuid) -> Value {
    let (_, body) = call(s, Method::GET, &format!("/api/v1/operations/{id}"), None).await;
    body["data"].clone()
}

async fn starting_commit(id: i64) -> Option<String> {
    db::sql("SELECT starting_commit FROM instances WHERE id = ?1")
        .unwrap()
        .bind(id)
        .scalar::<Option<String>>()
        .await
        .unwrap()
        .flatten()
}

/// Conn is reached on the host's forwarded loopback port, so a VM without a reported NAT address is still created.
#[laravel::test(app = mac_app_without_address)]
async fn a_macos_create_without_an_address_succeeds(app: Application) {
    let s = state(&app).await;
    mac_node(&s, NODE, "macos", true).await;
    let project = project().await;
    let (id, operation) = super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        clone(project, NODE, "mac-base"),
    )
    .await
    .unwrap();
    super::tests::settle(&s, &json!({"id": operation.id.to_string()})).await;

    let done = operation_view(&s, operation.id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let instance = idb::get(id).await.unwrap().unwrap();
    assert_eq!(instance.status, idb::status::ACTIVE);
    assert_eq!(instance.address, None);
    assert_eq!(starting_commit(id).await.as_deref(), Some(COMMIT));
}

/// A create whose answer has no full commit SHA fails instead of recording an empty commit, and its rollback destroys
/// the VM before the Instance is marked failed.
async fn create_without_a_valid_commit_fails(app: Application) {
    let s = state(&app).await;
    mac_node(&s, NODE, "macos", true).await;
    let project = project().await;
    let (id, operation) = super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        clone(project, NODE, "mac-base"),
    )
    .await
    .unwrap();
    super::tests::settle(&s, &json!({"id": operation.id.to_string()})).await;

    let done = operation_view(&s, operation.id).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(
        done["error_code"], "instance.create_answer_invalid",
        "{done}"
    );
    let instance = idb::get(id).await.unwrap().unwrap();
    assert_eq!(instance.status, idb::status::FAILED);
    assert_eq!(starting_commit(id).await, None);
    let runs = s.bus.agent().unwrap().runs();
    let kinds: Vec<&str> = runs.iter().map(|run| run.kind.as_str()).collect();
    assert_eq!(
        kinds,
        [action::INSTANCE_CREATE, action::INSTANCE_DESTROY],
        "the rollback destroys the VM the create made"
    );
    assert_eq!(runs[1].node, NODE);
    assert_eq!(runs[1].params["instance_id"], id);
}

#[laravel::test(app = mac_app_without_commit)]
async fn a_macos_create_without_a_commit_fails_and_destroys_its_vm(app: Application) {
    create_without_a_valid_commit_fails(app).await;
}

#[laravel::test(app = mac_app_with_short_commit)]
async fn a_macos_create_with_a_short_commit_fails_and_destroys_its_vm(app: Application) {
    create_without_a_valid_commit_fails(app).await;
}

/// A rollback destroy that fails surfaces as `instance.rollback_destroy_failed`, which keeps the task's VM slot held.
#[laravel::test(app = mac_app_whose_checkout_and_destroy_fail)]
async fn a_failed_rollback_destroy_fails_the_create_with_its_own_code(app: Application) {
    let s = state(&app).await;
    mac_node(&s, NODE, "macos", true).await;
    let project = project().await;
    let (id, operation) = super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        clone(project, NODE, "mac-base"),
    )
    .await
    .unwrap();
    super::tests::settle(&s, &json!({"id": operation.id.to_string()})).await;

    let done = operation_view(&s, operation.id).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(
        done["error_code"], INSTANCE_ROLLBACK_DESTROY_FAILED,
        "{done}"
    );
    let error = done["error"].as_str().unwrap();
    assert!(error.contains("checkout failed"), "{error}");
    assert!(error.contains("VM still there"), "{error}");
    assert_eq!(
        idb::get(id).await.unwrap().unwrap().status,
        idb::status::FAILED
    );
    assert!(
        s.bus
            .agent()
            .unwrap()
            .runs()
            .iter()
            .any(|run| run.kind == action::INSTANCE_DESTROY)
    );
}

/// A macOS Instance branches from its Project's default branch, so a Project without one is refused before anything
/// is made.
#[laravel::test(app = mac_app)]
async fn a_project_without_a_default_branch_is_refused(app: Application) {
    let s = state(&app).await;
    mac_node(&s, NODE, "macos", true).await;
    let project = project_branching_from(None).await;
    let refused = super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        clone(project, NODE, "mac-base"),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(refused.code, "validation.failed");
    assert_eq!(instances().await, 0);
    assert!(s.bus.agent().unwrap().runs().is_empty());
}
