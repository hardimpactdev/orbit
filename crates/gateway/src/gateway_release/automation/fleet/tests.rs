use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::http::{Method, StatusCode};
use laravel::Application;
use orbit_proto::action;
use serde_json::{Value, json};

use super::super::{Change, change, records, tick};
use super::*;
use crate::{
    api::tests::{TestState, call, record_serving, state as gateway_state},
    gateway_release::{self, ResultRecord},
    github::release::Inspection,
    operations,
};

const ORIGINAL: &str = "1111111111111111111111111111111111111111";
const GATEWAY: &str = "2222222222222222222222222222222222222222";
const AGENT: &str = "3333333333333333333333333333333333333333";
const NEXT: &str = "4444444444444444444444444444444444444444";
const DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BAD_DIGEST: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn testing() -> Application {
    crate::app::testing_with(|state| {
        let agent = crate::bus::fake::Agent::new(|kind, params| {
            if kind == action::TOOL_CONVERGE {
                let tool = &params["tools"][0];
                let digest = &tool["release"]["sha256"];
                if digest == BAD_DIGEST {
                    return Ok(json!({"tools": [{
                        "id": tool["id"], "status": "failed",
                        "error_code": "tool.agent_health_check_failed", "error": "failed health check"
                    }]}));
                }
                return Ok(json!({"tools": [{
                    "id": tool["id"], "status": "installed", "outcome": "unchanged",
                    "installed_version": tool["desired_version"],
                    "source_sha256": digest, "binary_sha256": DIGEST,
                }]}));
            }
            Ok(json!({"roles": {}}))
        });
        state.bus = Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

fn pin(sha: &str, digest: &str) -> Release {
    Release {
        url: format!("https://assets.example/{sha}.tar.gz"),
        sha256: digest.into(),
        source: "orbit-agent".into(),
        unit: None,
    }
}

async fn node(gateway: &TestState, name: &str, roles: &[&str], online: bool) {
    let now = Utc::now();
    db::insert_node(name, "host", &[], now).await.unwrap();
    for role in roles {
        db::set_role(name, role, "active", now).await.unwrap();
    }
    if online {
        let mut heartbeat = crate::presence::test_beat(name);
        heartbeat.seal_key = gateway.bus.agent().unwrap().seal_key(name);
        db::record_seal_key(name, &heartbeat.seal_key)
            .await
            .unwrap();
        gateway.presence.test_put(heartbeat, now);
    }
}

async fn tool(node: &str) -> Tool {
    tools::find(node, tools::AGENT_MANAGER, tools::AGENT_PACKAGE)
        .await
        .unwrap()
        .unwrap()
}

async fn check(
    gateway: &TestState,
    current: &str,
    gateway_candidate: Option<&str>,
    agent_candidate: Option<&str>,
) -> Work {
    tick(
        gateway,
        || Some(current.to_owned()),
        async |_, _| {
            Ok(Inspection {
                head: gateway_candidate
                    .or(agent_candidate)
                    .unwrap_or(current)
                    .to_owned(),
                green: gateway_candidate.map(str::to_owned),
            })
        },
        async |_| Ok(agent_candidate.map(str::to_owned)),
        async |sha, _| Ok(pin(&sha, DIGEST)),
    )
    .await
    .unwrap()
}

async fn verify(mut operation: db::Operation) {
    gateway_release::finish_gateway_release(
        &mut operation,
        Ok(json!(ResultRecord::verified("/test/backup".into()))),
    )
    .await
    .unwrap();
}

async fn finish(gateway: &TestState, id: Uuid, expected: db::Status) -> db::Operation {
    let operation = operations::wait_settled(gateway, id, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(operation.status, expected, "{operation:?}");
    assert!(matches!(
        settle(&state().await.unwrap()).await.unwrap(),
        Some(Work::Recheck)
    ));
    operation
}

#[laravel::test(app = testing)]
async fn rolls_out_combined_agent_only_and_gateway_only_releases(app: Application) {
    record_serving().await;
    let gateway = gateway_state(&app).await;
    change(Change::Enable).await.unwrap();
    node(&gateway, "prod1", &[], true).await;
    node(&gateway, "db", &["database"], true).await;
    node(&gateway, "offline", &[], false).await;
    node(&gateway, "already-current", &[], true).await;
    let current_tool = tool("already-current").await;
    tools::set_intent(
        current_tool.id,
        Some(AGENT),
        None,
        Some(&pin(AGENT, DIGEST)),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    tools::set_installed(current_tool.id, Some(AGENT), Some(DIGEST), Utc::now())
        .await
        .unwrap();
    let mut heartbeat = gateway
        .presence
        .online_heartbeat("already-current")
        .unwrap();
    heartbeat.runtime_version = Some(AGENT.into());
    heartbeat.sha256 = Some(DIGEST.into());
    gateway.presence.test_put(heartbeat, Utc::now());

    let Work::Gateway(release) = check(&gateway, ORIGINAL, Some(GATEWAY), Some(AGENT)).await else {
        panic!("Gateway release must be first");
    };
    assert!(matches!(
        check(&gateway, GATEWAY, None, Some(AGENT)).await,
        Work::Idle
    ));
    assert!(tool("prod1").await.release.is_none());
    verify(release).await;

    // The verified release and fleet record are read anew, as after the Gateway swap.
    let Work::Fleet(rollout) = check(&gateway, GATEWAY, Some(NEXT), Some(AGENT)).await else {
        panic!("verified Gateway handover needs a fleet rollout before another release");
    };
    assert_eq!(
        rollout.operation.input,
        json!({"nodes": ["already-current", "prod1", "db"], "full": true})
    );
    let canary = tool("prod1").await;
    assert_eq!(canary.desired_version.as_deref(), Some(AGENT));
    assert_eq!(canary.release, Some(pin(AGENT, DIGEST)));
    assert!(tool("offline").await.release.is_none());
    let id = rollout.operation.id;
    let agent = gateway.bus.agent().unwrap();
    agent.hold_kind(action::TOOL_CONVERGE);
    rollout.start(&gateway);
    agent.wait_for_held_receipt().await;
    let sent: Vec<_> = agent
        .runs()
        .into_iter()
        .filter(|run| run.kind == action::TOOL_CONVERGE)
        .map(|run| run.node)
        .collect();
    assert_eq!(sent, ["prod1"]);
    assert!(
        matches!(settle(&state().await.unwrap()).await.unwrap(), Some(Work::WaitForFleet(waiting)) if waiting == id)
    );
    gateway.bus.release_held();
    finish(&gateway, id, db::Status::Succeeded).await;
    assert_eq!(
        state()
            .await
            .unwrap()
            .last_rolled_out_gateway_sha
            .as_deref(),
        Some(GATEWAY)
    );

    let Work::Fleet(agent_only) = check(&gateway, GATEWAY, None, Some(NEXT)).await else {
        panic!("agent-only green build needs a fleet rollout");
    };
    assert_eq!(agent_only.operation.input["full"], false);
    assert_eq!(tool("prod1").await.desired_version.as_deref(), Some(NEXT));
    let id = agent_only.operation.id;
    agent_only.start(&gateway);
    finish(&gateway, id, db::Status::Succeeded).await;
    let mut heartbeat = gateway
        .presence
        .online_heartbeat("already-current")
        .unwrap();
    heartbeat.runtime_version = Some(NEXT.into());
    gateway.presence.test_put(heartbeat, Utc::now());
    assert!(!records::active().await.unwrap());

    let Work::Gateway(release) = check(&gateway, GATEWAY, Some(NEXT), None).await else {
        panic!("Gateway-only build needs a Gateway release");
    };
    verify(release).await;
    let Work::Fleet(gateway_only) = check(&gateway, NEXT, None, None).await else {
        panic!("Gateway-only release needs a full fleet converge");
    };
    assert_eq!(gateway_only.operation.input["full"], true);
    assert_eq!(tool("prod1").await.release, Some(pin(NEXT, DIGEST)));
    let id = gateway_only.operation.id;
    gateway_only.start(&gateway);
    finish(&gateway, id, db::Status::Succeeded).await;
    let (_, status) = call(
        &gateway,
        Method::GET,
        "/api/v1/gateway/release-automation",
        None,
    )
    .await;
    let fleet = &status["data"]["fleet"];
    assert_eq!(fleet["last_rolled_out_gateway_sha"], NEXT);
    assert_eq!(fleet["last_rolled_out_agent_sha"], NEXT);
    assert_eq!(fleet["latest"]["operation_id"], id.to_string());
    assert_eq!(fleet["latest"]["status"], "succeeded");
}

#[laravel::test(app = testing)]
async fn batch_uses_highest_role_risk_and_breaks_ties_by_node_name(app: Application) {
    let gateway = gateway_state(&app).await;
    for (name, roles) in [
        ("aaa-ingress", &["ingress", "app-dev"][..]),
        ("app-prod", &["app-prod"]),
        ("database", &["database", "app-dev"]),
        ("a-vpn", &["vpn"]),
        ("websocket", &["websocket"]),
        ("ci", &["ci-runner"]),
        ("sabre", &["app-dev"]),
        ("prod1", &[]),
    ] {
        node(&gateway, name, roles, true).await;
    }
    let batch = Batch::select(&gateway, Some(AGENT)).await.unwrap();
    assert_eq!(
        batch.nodes,
        [
            "prod1",
            "sabre",
            "ci",
            "a-vpn",
            "database",
            "websocket",
            "app-prod",
            "aaa-ingress"
        ]
    );
    assert_eq!(batch.repin.len(), batch.nodes.len());
}

#[laravel::test(app = testing)]
async fn busy_admission_leaves_pins_alone_and_canary_failure_pauses_until_resume(app: Application) {
    record_serving().await;
    let gateway = gateway_state(&app).await;
    change(Change::Enable).await.unwrap();
    node(&gateway, "canary", &[], true).await;
    node(&gateway, "db", &["database"], true).await;
    let claim = gateway
        .locks
        .try_claim([Key::new(ResourceKind::Node, "db")])
        .unwrap();
    assert!(matches!(
        check(&gateway, GATEWAY, None, Some(AGENT)).await,
        Work::Busy(_)
    ));
    assert!(super::super::state().await.unwrap().running());
    assert!(tool("canary").await.desired_version.is_none());
    assert!(tool("db").await.release.is_none());
    let busy = state().await.unwrap().latest.unwrap();
    assert_eq!(busy.status, Status::Busy);
    assert_eq!(busy.error_code.as_deref(), Some("operation.target_busy"));
    assert!(busy.operation_id.is_none());
    assert!(db::running_operations().await.unwrap().is_empty());
    drop(claim);
    wait_until_available(&gateway, &busy.nodes).await.unwrap();

    let Work::Fleet(rollout) = tick(
        &gateway,
        || Some(GATEWAY.to_owned()),
        async |_, _| {
            Ok(Inspection {
                head: AGENT.into(),
                green: None,
            })
        },
        async |_| Ok(Some(AGENT.into())),
        async |sha, _| Ok(pin(&sha, BAD_DIGEST)),
    )
    .await
    .unwrap() else {
        panic!("freed node should admit the rollout");
    };
    let id = rollout.operation.id;
    rollout.start(&gateway);
    let operation = finish(&gateway, id, db::Status::Failed).await;
    assert!(operation.error.unwrap().contains("db: not converged"));
    let (status, body) = call(
        &gateway,
        Method::GET,
        "/api/v1/gateway/release-automation",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let data = &body["data"];
    assert_eq!(data["pause"]["reason"], "fleet_rollout_failed");
    assert_eq!(data["fleet"]["latest"]["status"], "failed");
    assert_eq!(
        data["fleet"]["latest"]["error_code"],
        "tool.agent_health_check_failed"
    );
    assert_eq!(data["fleet"]["last_rolled_out_agent_sha"], Value::Null);
    assert!(matches!(
        check(&gateway, GATEWAY, Some(NEXT), Some(AGENT)).await,
        Work::Idle
    ));

    let (status, body) = call(
        &gateway,
        Method::POST,
        "/api/v1/gateway/release-automation/resume",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["paused"], false);
}

#[laravel::test(app = testing)]
async fn missing_asset_origin_fails_without_admitting_a_converge_or_changing_pins(
    app: Application,
) {
    let gateway = gateway_state(&app).await;
    change(Change::Enable).await.unwrap();
    node(&gateway, "prod1", &[], true).await;
    let release = gateway_release::service().await.unwrap();
    let result = tick(
        &gateway,
        || Some(GATEWAY.to_owned()),
        async |_, _| {
            Ok(Inspection {
                head: AGENT.into(),
                green: None,
            })
        },
        async |_| Ok(Some(AGENT.into())),
        async |sha, platform| {
            gateway_release::agent_assets::rollout_pin(
                &release.source,
                &gateway.github_api,
                &sha,
                platform,
            )
            .await
        },
    )
    .await
    .unwrap();
    assert!(matches!(result, Work::Idle));
    let attempt = state().await.unwrap().latest.unwrap();
    assert_eq!(attempt.status, Status::Failed);
    assert_eq!(
        attempt.error_code.as_deref(),
        Some("gateway.agent_assets_disabled")
    );
    assert!(attempt.operation_id.is_none());
    assert!(db::running_operations().await.unwrap().is_empty());
    assert!(tool("prod1").await.release.is_none());
}

fn platform_pin(sha: &str, platform: Platform) -> Release {
    Release {
        url: format!("https://assets.example/{sha}-{}.tar.gz", platform.as_str()),
        ..pin(sha, DIGEST)
    }
}

async fn mac(gateway: &TestState, name: &str, online: bool) {
    node(gateway, name, &[], online).await;
    db::node_settings::set_platform(name, "macos")
        .await
        .unwrap();
}

/// Runs one agent-only automation pass and records each platform it resolved.
async fn agent_pass(
    gateway: &TestState,
    darwin_built: bool,
    resolved: &Mutex<Vec<Platform>>,
) -> Work {
    tick(
        gateway,
        || Some(GATEWAY.to_owned()),
        async |_, _| {
            Ok(Inspection {
                head: AGENT.into(),
                green: None,
            })
        },
        async |_| Ok(Some(AGENT.into())),
        async |sha, platform| {
            resolved.lock().unwrap().push(platform);
            if platform == Platform::DarwinArm64 && !darwin_built {
                return Err(crate::api::ApiError::new(
                    StatusCode::NOT_FOUND,
                    "gateway.agent_asset_missing",
                    "No agent build exists for this commit.",
                ));
            }
            Ok(platform_pin(&sha, platform))
        },
    )
    .await
    .unwrap()
}

async fn macos_updates() -> Vec<(String, Value)> {
    let mut updates: Vec<_> = db::running_operations()
        .await
        .unwrap()
        .into_iter()
        .filter(|op| op.kind == operations::tools::UPDATE)
        .map(|op| (op.node, op.input))
        .collect();
    updates.sort_by(|a, b| a.0.cmp(&b.0));
    updates
}

#[laravel::test(app = testing)]
async fn online_macos_agents_update_outside_the_linux_converge(app: Application) {
    let gateway = gateway_state(&app).await;
    node(&gateway, "prod1", &[], true).await;
    mac(&gateway, "mac1", true).await;
    mac(&gateway, "mac-asleep", false).await;
    node(&gateway, "ipad", &[], true).await;
    db::node_settings::set_platform("ipad", "ipados")
        .await
        .unwrap();
    let batch = Batch::select(&gateway, Some(AGENT)).await.unwrap();
    assert_eq!(batch.nodes, ["prod1"]);
    let names = |tools: &[Tool]| tools.iter().map(|t| t.node.clone()).collect::<Vec<_>>();
    assert_eq!(names(&batch.repin), ["prod1"]);
    assert_eq!(names(&batch.macos), ["mac1"]);
}

#[laravel::test(app = testing)]
async fn rollout_resolves_each_platform_once_and_pins_its_nodes(app: Application) {
    record_serving().await;
    let gateway = gateway_state(&app).await;
    change(Change::Enable).await.unwrap();
    node(&gateway, "prod1", &[], true).await;
    node(&gateway, "prod2", &[], true).await;
    mac(&gateway, "mac1", true).await;
    mac(&gateway, "mac2", true).await;
    let agent = gateway.bus.agent().unwrap();
    agent.hold_kind(action::TOOL_UPDATE);
    let resolved = Mutex::new(Vec::new());
    let Work::Fleet(rollout) = agent_pass(&gateway, true, &resolved).await else {
        panic!("a new agent build needs a fleet rollout");
    };
    let mut resolved = resolved.into_inner().unwrap();
    resolved.sort_by_key(|platform| platform.as_str());
    assert_eq!(resolved, [Platform::DarwinArm64, Platform::LinuxX86_64]);
    assert_eq!(rollout.operation.input["nodes"], json!(["prod1", "prod2"]));
    for (name, platform) in [
        ("prod1", Platform::LinuxX86_64),
        ("prod2", Platform::LinuxX86_64),
        ("mac1", Platform::DarwinArm64),
        ("mac2", Platform::DarwinArm64),
    ] {
        let tool = tool(name).await;
        assert_eq!(tool.desired_version.as_deref(), Some(AGENT), "{name}");
        assert_eq!(tool.release, Some(platform_pin(AGENT, platform)), "{name}");
    }
    let updates = macos_updates().await;
    assert_eq!(
        updates
            .iter()
            .map(|(node, _)| node.as_str())
            .collect::<Vec<_>>(),
        ["mac1", "mac2"]
    );
    assert!(
        updates
            .iter()
            .all(|(_, input)| input["desired_version"] == AGENT)
    );
}

#[laravel::test(app = testing)]
async fn a_commit_without_a_macos_build_rolls_out_to_linux_and_skips_macos(app: Application) {
    record_serving().await;
    let gateway = gateway_state(&app).await;
    change(Change::Enable).await.unwrap();
    node(&gateway, "prod1", &[], true).await;
    mac(&gateway, "mac1", true).await;
    let Work::Fleet(rollout) = agent_pass(&gateway, false, &Mutex::new(Vec::new())).await else {
        panic!("Linux nodes still roll out without a macOS build");
    };
    assert_eq!(
        tool("prod1").await.release,
        Some(platform_pin(AGENT, Platform::LinuxX86_64))
    );
    let skipped = tool("mac1").await;
    assert!(skipped.desired_version.is_none());
    assert!(skipped.release.is_none());
    assert!(macos_updates().await.is_empty());
    let id = rollout.operation.id;
    rollout.start(&gateway);
    finish(&gateway, id, db::Status::Succeeded).await;
    let mut heartbeat = gateway.presence.online_heartbeat("prod1").unwrap();
    heartbeat.runtime_version = Some(AGENT.into());
    gateway.presence.test_put(heartbeat, Utc::now());

    // The skipped macOS agent starts no further rollout for the same commit.
    assert!(matches!(
        agent_pass(&gateway, false, &Mutex::new(Vec::new())).await,
        Work::Idle
    ));
    assert_eq!(
        state().await.unwrap().last_rolled_out_agent_sha.as_deref(),
        Some(AGENT)
    );
}

#[laravel::test(app = testing)]
async fn a_macos_only_fleet_does_not_hold_a_gateway_handover(app: Application) {
    record_serving().await;
    let gateway = gateway_state(&app).await;
    change(Change::Enable).await.unwrap();
    mac(&gateway, "mac1", true).await;
    let Work::Gateway(release) = check(&gateway, ORIGINAL, Some(GATEWAY), None).await else {
        panic!("first Gateway release");
    };
    verify(release).await;
    assert!(matches!(
        check(&gateway, GATEWAY, Some(NEXT), None).await,
        Work::Gateway(_)
    ));
}
