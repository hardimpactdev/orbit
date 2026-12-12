//! A restricted clone on a macOS runner node: one `instance.create` order that carries the typed `vm_template` and no
//! `source`, admitted without an `app-dev` role or a Linux default, and refused without leaving anything behind.

use axum::http::StatusCode;
use chrono::Utc;
use laravel::Application;
use orbit_extension::{MacRunner, RestrictedClone};
use orbit_proto::{action, instance::VmTemplate};
use serde_json::json;

use crate::api::tests::{TestState, state};
use crate::bus::{Bus, fake::Agent};
use crate::db::{self, conn as cdb, instances as idb};

const NODE: &str = "nick";

/// An agent that answers `instance.create` as a macOS host does: its VM's name, NAT address and Conn environment.
fn mac_app() -> Application {
    crate::app::testing_with(|state| {
        state.conn_ports = (3800, 3800);
        let agent = Agent::new(|kind, _| match kind {
            action::INSTANCE_CREATE => Ok(json!({
                "container": "task-vm",
                "address": "192.168.64.5",
                "conn": {"environment_id": "env-mac"},
            })),
            _ => Ok(json!({})),
        });
        state.bus = std::sync::Arc::new(
            Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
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
    let fields = db::projects::ProjectFields {
        name: "shop".into(),
        slug: "shop".into(),
        code: "SHO".into(),
        kind: "laravel-app".into(),
        repository_url: Some("https://github.com/a/shop".into()),
        repository_identity: Some("github.com/a/shop".into()),
        source_access: "github_app".into(),
        default_branch: Some("main".into()),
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
        files: Vec::new(),
        runner: Some(MacRunner {
            node: node.into(),
            vm_template: VmTemplate {
                name: template.into(),
            },
        }),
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

    let (id, operation) = super::clone_restricted(&s, clone(project, NODE, "mac-base"))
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
    assert_eq!(order.params["vm_template"], json!({"name": "mac-base"}));
    assert_eq!(order.params["instance_id"], id);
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
    assert_eq!(
        idb::vm_template(id).await.unwrap().as_deref(),
        Some("mac-base")
    );
    assert!(cdb::get(id).await.unwrap().is_some());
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

#[laravel::test(app = mac_app)]
async fn a_retried_clone_keeps_its_template(app: Application) {
    let s = state(&app).await;
    mac_node(&s, NODE, "macos", true).await;
    let project = project().await;
    let (id, operation) = super::clone_restricted(&s, clone(project, NODE, "mac-base"))
        .await
        .unwrap();
    super::tests::settle(&s, &json!({"id": operation.id.to_string()})).await;

    // The same placement replays the finished create; another template cannot take the Instance over.
    let (again, _) = super::clone_restricted(&s, clone(project, NODE, "mac-base"))
        .await
        .unwrap();
    assert_eq!(again, id);
    let refused = super::clone_restricted(&s, clone(project, NODE, "mac-other"))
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
        let refused = super::clone_restricted(&s, clone(project, node, template))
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
    // The node's one Conn port is another Instance's.
    let other =
        crate::api::instances::tests::instance_on(NODE, "blog", "laravel-app", "active").await;
    cdb::reserve(other, NODE, "10.44.0.20", s.conn_ports, Utc::now())
        .await
        .unwrap()
        .unwrap();
    let before = (instances().await, reservations().await);

    let refused = super::clone_restricted(&s, clone(project, NODE, "mac-base"))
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
