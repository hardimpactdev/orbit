use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::http::{Method, StatusCode};
use laravel::Application;
use orbit_proto::action;
use orbit_proto::macos_signing::MACOS_APP_SIGN_CAPABILITY;
use orbit_proto::state::KnownRoles;
use serde_json::{Value, json};

const CANARY_MAC_HOST: &str = "workstation-mac";
const SIGNING_HOST: &str = "signer-mac";
const TRUSTED_TEAM_ID: &str = "TEAMID1234";

use super::super::{
    Change, change, ios_auto, macos_auto, records, tick, tick_with_signing, tick_with_signing_gates,
};
use super::*;
use crate::{
    api::tests::{TestState, call, record_serving, state as hub_state},
    github::release::Inspection,
    hub_release::{
        self, ResultRecord,
        macos_signing::auto::{
            TRUSTED_BASELINE_SIGNER_BINARY_SHA256, TRUSTED_BASELINE_SIGNER_TARBALL_SHA256,
        },
    },
    operations,
};

const ORIGINAL: &str = "1111111111111111111111111111111111111111";
const HUB: &str = "2222222222222222222222222222222222222222";
const AGENT: &str = "3333333333333333333333333333333333333333";
const NEXT: &str = "4444444444444444444444444444444444444444";
const DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BAD_DIGEST: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const DARWIN_BINARY_DIGEST: &str =
    "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const DARWIN_NEXT_TARBALL_DIGEST: &str =
    "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const DARWIN_NEXT_BINARY_DIGEST: &str =
    "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
const TEST_ASSET_ORIGIN: &str = "https://hub.orbit";

fn test_origin() -> orbit_hub_core::release_assets::AssetOrigin {
    orbit_hub_core::release_assets::AssetOrigin::parse(TEST_ASSET_ORIGIN)
        .expect("valid test asset origin")
}

fn testing_with_darwin_origin() -> Application {
    use orbit_hub_core::release_assets::VerifiedDarwinPin;

    crate::app::testing_builder(|state| {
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
        state.hooks.verify_darwin_agent_pin = Some(|_, version, release| {
            let version = version.to_owned();
            let release = release.clone();
            Box::pin(async move {
                let origin = orbit_hub_core::release_assets::AssetOrigin::configured()
                    .expect("configured test origin");
                let (tarball, binary) = if version == AGENT {
                    (DIGEST, DARWIN_BINARY_DIGEST)
                } else if version == NEXT {
                    (DARWIN_NEXT_TARBALL_DIGEST, DARWIN_NEXT_BINARY_DIGEST)
                } else {
                    return Err(crate::api::ApiError::conflict(
                        DARWIN_ASSET_NOT_READY,
                        "No verified retained signed macOS agent build is ready for this commit.",
                    )
                    .with_details(json!({
                        "platform": Platform::DarwinArm64.as_str(),
                        "reason": "missing",
                        "retryable": true,
                    })));
                };
                let mut expected = origin.pin(&version, Platform::DarwinArm64, tarball.into());
                // A pin carrying a manifest identity must name this retained executable.
                let identity = release.manifest.as_deref().is_none_or(|manifest| {
                    manifest.platform == "darwin-arm64"
                        && manifest.binary_sha256.as_deref() == Some(binary)
                });
                expected.manifest.clone_from(&release.manifest);
                if release != expected || !identity {
                    return Err(crate::api::ApiError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "tool.release_invalid",
                        "macOS agent pin does not match verified retained signed archive",
                    ));
                }
                Ok(VerifiedDarwinPin {
                    commit: version,
                    release: expected,
                    archive_bytes: 256,
                    binary_sha256: binary.into(),
                    binary_bytes: 128,
                })
            })
        });
    })
    .with_config(|config, _| {
        config.set(test_origin());
    })
    .create()
}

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
        manifest: None,
    }
}

async fn node(app_state: &AppState, name: &str, roles: &[&str], online: bool) {
    let now = Utc::now();
    db::insert_node(name, "host", &[], now).await.unwrap();
    for role in roles {
        db::set_role(name, role, "active", now).await.unwrap();
    }
    if online {
        let mut heartbeat = crate::presence::test_beat(name);
        heartbeat.seal_key = app_state.bus.agent().unwrap().seal_key(name);
        db::record_seal_key(name, &heartbeat.seal_key)
            .await
            .unwrap();
        app_state.presence.test_put(heartbeat, now);
    }
}

async fn tool(node: &str) -> Tool {
    tools::find(node, tools::ORBIT_MANAGER, tools::AGENT_PACKAGE)
        .await
        .unwrap()
        .unwrap()
}

async fn check(
    app_state: &AppState,
    current: &str,
    hub_candidate: Option<&str>,
    agent_candidate: Option<&str>,
) -> Work {
    tick(
        app_state,
        || Some(current.to_owned()),
        async |_, _| {
            Ok(Inspection {
                head: hub_candidate
                    .or(agent_candidate)
                    .unwrap_or(current)
                    .to_owned(),
                green: hub_candidate.map(str::to_owned),
            })
        },
        async |_| Ok(agent_candidate.map(str::to_owned)),
        async |sha, platform| {
            Ok(match platform {
                Platform::LinuxX86_64 | Platform::LinuxAarch64 => {
                    ResolvedPin::linux(pin(&sha, DIGEST))
                }
                Platform::DarwinArm64 => {
                    ResolvedPin::darwin(pin(&sha, DIGEST), DARWIN_BINARY_DIGEST.into())
                }
            })
        },
    )
    .await
    .unwrap()
}

async fn verify(mut operation: db::Operation) {
    hub_release::finish_hub_release(
        &mut operation,
        Ok(json!(ResultRecord::verified("/test/backup".into()))),
    )
    .await
    .unwrap();
}

async fn finish(app_state: &TestState, id: Uuid, expected: db::Status) -> db::Operation {
    let operation = operations::wait_settled(app_state, id, Duration::from_secs(10))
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
async fn rolls_out_combined_agent_only_and_hub_only_releases(app: Application) {
    record_serving().await;
    let app_state = hub_state(&app).await;
    change(Change::Enable).await.unwrap();
    node(&app_state, "prod1", &[], true).await;
    node(&app_state, "db", &["database"], true).await;
    node(&app_state, "offline", &[], false).await;
    node(&app_state, "already-current", &[], true).await;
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
    let mut heartbeat = app_state.presence.online_agent("already-current").unwrap();
    heartbeat.runtime_version = Some(AGENT.into());
    heartbeat.sha256 = Some(DIGEST.into());
    app_state
        .presence
        .test_put_agent("already-current", heartbeat, Utc::now());

    let Work::Hub(release) = check(&app_state, ORIGINAL, Some(HUB), Some(AGENT)).await else {
        panic!("Hub release must be first");
    };
    assert!(matches!(
        check(&app_state, HUB, None, Some(AGENT)).await,
        Work::Idle
    ));
    assert!(tool("prod1").await.release.is_none());
    verify(release).await;

    // The verified release and fleet record are read anew, as after the Hub swap.
    let Work::Fleet(rollout) = check(&app_state, HUB, Some(NEXT), Some(AGENT)).await else {
        panic!("verified Hub handover needs a fleet rollout before another release");
    };
    // A new Hub still rolls out, but never full: each node reconciles only its drifted roles.
    assert_eq!(
        rollout.operation.input,
        json!({"nodes": ["already-current", "prod1", "db"], "full": false, "agent_fleet":true})
    );
    let canary = tool("prod1").await;
    assert_eq!(canary.desired_version.as_deref(), Some(AGENT));
    assert_eq!(canary.release, Some(pin(AGENT, DIGEST)));
    assert!(tool("offline").await.release.is_none());
    let id = rollout.operation.id;
    let agent = app_state.bus.agent().unwrap();
    agent.hold_kind(action::TOOL_CONVERGE);
    rollout.start(&app_state);
    // The canary swaps first and db waits for it. The agent already running the target is in sync:
    // a selective converge sends it no `tool.converge` at all.
    while agent.pending_count() < 1 {
        agent.wait_for_held_receipt().await;
    }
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
    app_state.bus.release_held();
    finish(&app_state, id, db::Status::Succeeded).await;
    assert!(
        agent
            .runs()
            .iter()
            .any(|run| run.kind == action::TOOL_CONVERGE && run.node == "db")
    );
    assert_eq!(
        state().await.unwrap().last_rolled_out_hub_sha.as_deref(),
        Some(HUB)
    );

    let Work::Fleet(agent_only) = check(&app_state, HUB, None, Some(NEXT)).await else {
        panic!("agent-only green build needs a fleet rollout");
    };
    assert_eq!(agent_only.operation.input["full"], false);
    assert_eq!(tool("prod1").await.desired_version.as_deref(), Some(NEXT));
    let id = agent_only.operation.id;
    agent_only.start(&app_state);
    finish(&app_state, id, db::Status::Succeeded).await;
    let mut heartbeat = app_state.presence.online_agent("already-current").unwrap();
    heartbeat.runtime_version = Some(NEXT.into());
    app_state
        .presence
        .test_put_agent("already-current", heartbeat, Utc::now());
    assert!(!records::active().await.unwrap());

    let Work::Hub(release) = check(&app_state, HUB, Some(NEXT), None).await else {
        panic!("Hub-only build needs a Hub release");
    };
    verify(release).await;
    let Work::Fleet(hub_only) = check(&app_state, NEXT, None, None).await else {
        panic!("Hub-only release needs a selective fleet converge");
    };
    assert_eq!(hub_only.operation.input["full"], false);
    assert_eq!(tool("prod1").await.release, Some(pin(NEXT, DIGEST)));
    let id = hub_only.operation.id;
    hub_only.start(&app_state);
    finish(&app_state, id, db::Status::Succeeded).await;
    let (_, status) = call(
        &app_state,
        Method::GET,
        "/api/v1/hub/release-automation",
        None,
    )
    .await;
    let fleet = &status["data"]["fleet"];
    assert_eq!(fleet["last_rolled_out_hub_sha"], NEXT);
    assert_eq!(fleet["latest"]["hub_sha"], NEXT);
    assert_eq!(fleet["last_rolled_out_agent_sha"], NEXT);
    assert_eq!(fleet["latest"]["operation_id"], id.to_string());
    assert_eq!(fleet["latest"]["status"], "succeeded");
}

/// Marks `name`'s agent Tool installed at `sha` and its heartbeat running it, so the agent is neither behind nor
/// to repin, and brings the node online.
async fn run_agent(app_state: &TestState, name: &str, sha: &str) {
    let agent = tool(name).await;
    tools::set_intent(
        agent.id,
        Some(sha),
        None,
        Some(&pin(sha, DIGEST)),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    tools::set_installed(agent.id, Some(sha), Some(DIGEST), Utc::now())
        .await
        .unwrap();
    let mut heartbeat = crate::presence::test_beat(name);
    heartbeat.seal_key = app_state.bus.agent().unwrap().seal_key(name);
    db::record_seal_key(name, &heartbeat.seal_key)
        .await
        .unwrap();
    heartbeat.runtime_version = Some(sha.into());
    heartbeat.sha256 = Some(DIGEST.into());
    app_state.presence.test_put(heartbeat, Utc::now());
}

/// A node that was offline while a promotion rolled out is planned again on its next presence, from its own
/// report: the fleet-wide "nothing changed" (same Hub, same agent, nothing behind) never skips it. Once it
/// converged, a second pass admits nothing.
#[laravel::test(app = testing)]
async fn a_node_offline_during_a_rollout_catches_up_on_return_and_a_second_pass_is_idle(
    app: Application,
) {
    record_serving().await;
    let app_state = hub_state(&app).await;
    change(Change::Enable).await.unwrap();
    node(&app_state, "prod1", &[], true).await;
    node(&app_state, "late", &["database"], false).await;
    run_agent(&app_state, "prod1", AGENT).await;

    let Work::Hub(release) = check(&app_state, ORIGINAL, Some(HUB), Some(AGENT)).await else {
        panic!("Hub release must be first");
    };
    verify(release).await;
    let Work::Fleet(rollout) = check(&app_state, HUB, None, Some(AGENT)).await else {
        panic!("the verified Hub rolls out to the fleet");
    };
    assert_eq!(
        rollout.operation.input,
        json!({"nodes": ["prod1"], "full": false, "agent_fleet":true}),
        "the offline node is not admitted"
    );
    let id = rollout.operation.id;
    rollout.start(&app_state);
    finish(&app_state, id, db::Status::Succeeded).await;
    assert!(
        matches!(check(&app_state, HUB, None, Some(AGENT)).await, Work::Idle),
        "nothing changed while the node stays offline"
    );

    // It returns already running the target agent: only its missed converge brings it into a rollout.
    run_agent(&app_state, "late", AGENT).await;
    let Work::Fleet(catch_up) = check(&app_state, HUB, None, Some(AGENT)).await else {
        panic!("a returning node that missed the rollout is planned again");
    };
    assert_eq!(catch_up.operation.input["full"], false);
    assert!(
        catch_up.operation.input["nodes"]
            .as_array()
            .unwrap()
            .contains(&json!("late")),
        "{}",
        catch_up.operation.input
    );
    let id = catch_up.operation.id;
    catch_up.start(&app_state);
    finish(&app_state, id, db::Status::Succeeded).await;

    // The second pass: every node reached for this target, nothing behind, so no converge at all.
    let orders = app_state.bus.agent().unwrap().runs().len();
    assert!(matches!(
        check(&app_state, HUB, None, Some(AGENT)).await,
        Work::Idle
    ));
    assert_eq!(app_state.bus.agent().unwrap().runs().len(), orders);
}

#[laravel::test(app = testing)]
async fn batch_uses_highest_role_risk_and_breaks_ties_by_node_name(app: Application) {
    let app_state = hub_state(&app).await;
    for (name, roles) in [
        ("aaa-ingress", &["ingress", "app-dev"][..]),
        ("app-prod", &["app-prod"]),
        ("database", &["database", "app-dev"]),
        ("a-vpn", &["vpn", "dns"]),
        ("a-dns", &["dns"]),
        ("b-nats", &["nats"]),
        ("websocket", &["websocket"]),
        ("ci", &["ci-runner"]),
        ("sabre", &["app-dev"]),
        ("prod1", &[]),
    ] {
        node(&app_state, name, roles, true).await;
    }
    let batch = Batch::select(&app_state, Some(AGENT)).await.unwrap();
    assert_eq!(
        batch.nodes,
        [
            "prod1",
            "sabre",
            "ci",
            "a-dns",
            "a-vpn",
            "b-nats",
            "database",
            "websocket",
            "app-prod",
            "aaa-ingress"
        ]
    );
    assert_eq!(batch.repin.len(), batch.nodes.len());
}

#[laravel::test(app = testing)]
async fn serving_host_always_ranks_last_for_every_role_combination(app: Application) {
    let mut app_state = (*hub_state(&app).await).clone();
    // Pick a lexicographically first name so only serving-host precedence can place it last.
    app_state.serving_node = Some("aaa-hub".into());
    for (name, roles) in [
        ("zzz-ingress", &["ingress"][..]),
        ("app-prod", &["app-prod"]),
        ("database", &["database"]),
        ("app-dev", &["app-dev"]),
        ("bare", &[]),
    ] {
        node(&app_state, name, roles, true).await;
    }
    node(&app_state, "aaa-hub", &[], true).await;
    for roles in [
        &[][..],
        &["app-dev"][..],
        &["hub"][..],
        &["hub", "nats"][..],
        &["database", "vpn", "dns", "websocket"][..],
        &["app-prod"][..],
        &["ingress"][..],
        &["hub", "ingress"][..],
    ] {
        db::sql("DELETE FROM node_roles WHERE node = (SELECT id FROM nodes WHERE name = ?1)")
            .unwrap()
            .bind("aaa-hub")
            .statement()
            .await
            .unwrap();
        let now = Utc::now();
        for role in roles {
            db::set_role("aaa-hub", role, "active", now).await.unwrap();
        }
        let batch = Batch::select(&app_state, Some(AGENT)).await.unwrap();
        assert_eq!(
            batch.nodes.last().map(String::as_str),
            Some("aaa-hub"),
            "serving host must be last for roles {roles:?}, got {:?}",
            batch.nodes
        );
        assert_eq!(
            batch.nodes,
            [
                "app-dev",
                "bare",
                "database",
                "app-prod",
                "zzz-ingress",
                "aaa-hub"
            ],
            "ordinary nodes keep their role-risk order for serving roles {roles:?}"
        );
    }
}

#[laravel::test(app = testing)]
async fn fleet_rollout_converges_serving_host_last_after_other_nodes_succeed(app: Application) {
    let app_state = hub_state(&app).await;
    let serving = crate::api::tests::SERVING_NODE;
    change(Change::Enable).await.unwrap();
    // Replace the test fixture's agentless serving row with an adopted managed serving host.
    db::sql("DELETE FROM nodes WHERE name = ?1")
        .unwrap()
        .bind(serving)
        .statement()
        .await
        .unwrap();
    node(&app_state, serving, &["hub"], true).await;
    node(&app_state, "dev", &["app-dev"], true).await;
    node(&app_state, "prod", &["app-prod"], true).await;

    let Work::Hub(release) = check(&app_state, ORIGINAL, Some(HUB), Some(AGENT)).await else {
        panic!("Hub release must be first");
    };
    verify(release).await;

    let Work::Fleet(rollout) = check(&app_state, HUB, None, Some(AGENT)).await else {
        panic!("expected fleet rollout");
    };
    assert_eq!(
        rollout.operation.input["nodes"],
        json!(["dev", "prod", serving])
    );

    let id = rollout.operation.id;
    let agent = app_state.bus.agent().unwrap();
    agent.hold_kind(action::TOOL_CONVERGE);
    rollout.start(&app_state);

    let held_tool_order = || {
        agent
            .wire_orders()
            .into_iter()
            .rev()
            .find(|run| run.order.kind == action::TOOL_CONVERGE)
            .map(|run| run.order.id)
            .expect("expected a held tool.converge order")
    };

    // Phase 1: canary `dev` runs alone first.
    while agent.pending_count() < 1 {
        agent.wait_for_held_receipt().await;
    }
    let tool_nodes = || {
        agent
            .runs()
            .into_iter()
            .filter(|run| run.kind == action::TOOL_CONVERGE)
            .map(|run| run.node)
            .collect::<Vec<_>>()
    };
    assert_eq!(tool_nodes(), ["dev"]);

    // Phase 2: once `dev` succeeds, `prod` runs while the serving host still waits.
    assert!(app_state.bus.release_order(&held_tool_order()));
    while agent.pending_count() < 1 {
        agent.wait_for_held_receipt().await;
    }
    assert_eq!(tool_nodes(), ["dev", "prod"]);

    // Phase 3: only after `prod` succeeds does the serving host swap its agent.
    assert!(app_state.bus.release_order(&held_tool_order()));
    while agent.pending_count() < 1 {
        agent.wait_for_held_receipt().await;
    }
    assert_eq!(tool_nodes(), ["dev", "prod", serving]);

    app_state.bus.release_held();
    finish(&app_state, id, db::Status::Succeeded).await;
}

#[laravel::test(app = testing)]
async fn busy_admission_leaves_pins_alone_and_canary_failure_pauses_until_resume(app: Application) {
    record_serving().await;
    let app_state = hub_state(&app).await;
    change(Change::Enable).await.unwrap();
    node(&app_state, "canary", &[], true).await;
    node(&app_state, "db", &["database"], true).await;
    let claim = app_state
        .locks
        .try_claim([orbit_hub_core::testing::node_lock("db").await])
        .unwrap();
    assert!(matches!(
        check(&app_state, HUB, None, Some(AGENT)).await,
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
    wait_until_available(&app_state, &busy.nodes).await.unwrap();

    let bad_tick = async || {
        tick(
            &app_state,
            || Some(HUB.to_owned()),
            async |_, _| {
                Ok(Inspection {
                    head: AGENT.into(),
                    green: None,
                })
            },
            async |_| Ok(Some(AGENT.into())),
            async |sha, _| Ok(ResolvedPin::linux(pin(&sha, BAD_DIGEST))),
        )
        .await
        .unwrap()
    };
    for delay in [60, 300] {
        let Work::Fleet(rollout) = bad_tick().await else {
            panic!("freed node should admit the rollout");
        };
        let id = rollout.operation.id;
        rollout.start(&app_state);
        let operation = finish(&app_state, id, db::Status::Failed).await;
        assert!(operation.error.unwrap().contains("db: not converged"));
        assert!(!paused().await, "first two attempts defer before pausing");
        let deferred = latest().await;
        assert_eq!(deferred.status, Status::Deferred);
        assert_eq!(
            deferred.next_retry_at,
            Some(operation.finished_at.unwrap() + TimeDelta::seconds(delay))
        );
        make_due().await;
    }
    let Work::Fleet(rollout) = bad_tick().await else {
        panic!("third attempt should admit after backoff");
    };
    let id = rollout.operation.id;
    rollout.start(&app_state);
    let operation = finish(&app_state, id, db::Status::Failed).await;
    assert!(operation.error.unwrap().contains("db: not converged"));
    let (status, body) = call(
        &app_state,
        Method::GET,
        "/api/v1/hub/release-automation",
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
    // Same commit remains paused until resumed (only a strictly newer green commit auto-heals).
    assert!(matches!(bad_tick().await, Work::Idle));

    let (status, body) = call(
        &app_state,
        Method::POST,
        "/api/v1/hub/release-automation/resume",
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
    let app_state = hub_state(&app).await;
    change(Change::Enable).await.unwrap();
    node(&app_state, "prod1", &[], true).await;
    let release = hub_release::service().await.unwrap();
    let result = tick(
        &app_state,
        || Some(HUB.to_owned()),
        async |_, _| {
            Ok(Inspection {
                head: AGENT.into(),
                green: None,
            })
        },
        async |_| Ok(Some(AGENT.into())),
        async |sha, platform| {
            hub_release::agent_assets::rollout_pin(
                &release.source,
                &app_state.github_api,
                &sha,
                platform,
            )
            .await
            .map(ResolvedPin::linux)
        },
    )
    .await
    .unwrap();
    assert!(matches!(result, Work::Idle));
    let failed = latest().await;
    assert_eq!(failed.status, Status::Failed);
    assert_eq!(
        failed.error_code.as_deref(),
        Some("hub.agent_assets_disabled")
    );
    assert!(failed.operation_id.is_none());
    assert!(db::running_operations().await.unwrap().is_empty());
    assert!(tool("prod1").await.release.is_none());
}

fn platform_pin(sha: &str, platform: Platform) -> Release {
    test_origin().pin(sha, platform, DIGEST.into())
}

fn platform_resolved_pin(sha: &str, platform: Platform) -> ResolvedPin {
    let release = platform_pin(sha, platform);
    match platform {
        Platform::LinuxX86_64 | Platform::LinuxAarch64 => ResolvedPin::linux(release),
        Platform::DarwinArm64 => ResolvedPin::darwin(release, DARWIN_BINARY_DIGEST.into()),
    }
}

async fn mac(app_state: &AppState, name: &str, online: bool) {
    node(app_state, name, &[], online).await;
    db::node_settings::set_platform(name, "macos")
        .await
        .unwrap();
}

/// Runs one agent-only automation pass and records each platform it resolved.
async fn agent_pass(
    app_state: &TestState,
    darwin_built: bool,
    resolved: &Mutex<Vec<Platform>>,
) -> Work {
    tick(
        app_state,
        || Some(HUB.to_owned()),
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
                    "hub.agent_asset_missing",
                    "No agent build exists for this commit.",
                ));
            }
            Ok(platform_resolved_pin(&sha, platform))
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
    let app_state = hub_state(&app).await;
    node(&app_state, "prod1", &[], true).await;
    mac(&app_state, "mac1", true).await;
    mac(&app_state, "mac-asleep", false).await;
    node(&app_state, "ipad", &[], true).await;
    db::node_settings::set_platform("ipad", "ipados")
        .await
        .unwrap();
    let batch = Batch::select(&app_state, Some(AGENT)).await.unwrap();
    assert_eq!(batch.nodes, ["prod1"]);
    let names = |tools: &[Tool]| tools.iter().map(|t| t.node.clone()).collect::<Vec<_>>();
    assert_eq!(names(&batch.repin), ["prod1"]);
    assert_eq!(names(&batch.macos), ["mac1"]);
}

#[laravel::test(app = testing_with_darwin_origin)]
async fn rollout_resolves_each_platform_once_and_pins_its_nodes(app: Application) {
    record_serving().await;
    let app_state = hub_state(&app).await;
    change(Change::Enable).await.unwrap();
    node(&app_state, "prod1", &[], true).await;
    node(&app_state, "prod2", &[], true).await;
    mac(&app_state, "mac1", true).await;
    mac(&app_state, "mac2", true).await;
    let agent = app_state.bus.agent().unwrap();
    agent.hold_kind(action::TOOL_UPDATE);
    let resolved = Mutex::new(Vec::new());
    let Work::Fleet(rollout) = agent_pass(&app_state, true, &resolved).await else {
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
async fn a_macos_only_fleet_does_not_hold_a_hub_handover(app: Application) {
    record_serving().await;
    let app_state = hub_state(&app).await;
    change(Change::Enable).await.unwrap();
    mac(&app_state, "mac1", true).await;
    let Work::Hub(release) = check(&app_state, ORIGINAL, Some(HUB), None).await else {
        panic!("first Hub release");
    };
    verify(release).await;
    assert!(matches!(
        check(&app_state, HUB, Some(NEXT), None).await,
        Work::Hub(_)
    ));
}

/// A hand-over that only waits for busy nodes gives way to a newer Hub release, but never while a converge runs and
/// never when it failed on its own.
#[laravel::test(app = testing)]
async fn a_newer_hub_release_replaces_a_handover_that_waits_for_busy_nodes(app: Application) {
    let base = hub_state(&app).await;
    let app_state = scripted(
        &base,
        &script(&[("prod1", &[Swap::Busy(Some(ACTIVE_ORDERS))])]),
    );
    fleet_of_three(&app_state).await;
    let Work::Hub(release) = check(&app_state, ORIGINAL, Some(HUB), None).await else {
        panic!("first Hub release");
    };
    verify(release).await;
    db::sql("UPDATE hub_fleet_rollout SET last_rolled_out_hub_sha = ?1 WHERE id = 1")
        .unwrap()
        .bind(ORIGINAL)
        .update()
        .await
        .unwrap();

    // The hand-over itself comes first, and while its converge runs nothing else starts.
    let handover = check(&app_state, HUB, Some(NEXT), Some(AGENT)).await;
    assert!(matches!(handover, Work::Fleet(_)), "{handover:?}");
    assert!(matches!(
        check(&app_state, HUB, Some(NEXT), Some(AGENT)).await,
        Work::WaitForFleet(_)
    ));
    run_fleet(&app_state, handover, db::Status::Failed).await;
    assert_eq!(latest().await.status, Status::Deferred);

    // Nothing newer: it keeps waiting for its retry.
    assert!(matches!(
        check(&app_state, HUB, None, Some(AGENT)).await,
        Work::RetryFleet(_)
    ));
    // Another converge runs: the newer release waits for its end.
    let other = operations::record("web", action::NODE_CONVERGE, json!({}))
        .await
        .unwrap();
    assert!(matches!(
        check(&app_state, HUB, Some(NEXT), Some(AGENT)).await,
        Work::WaitForFleet(id) if id == other.id
    ));
    db::sql("UPDATE operations SET status = 'succeeded' WHERE id = ?1")
        .unwrap()
        .bind(other.id.to_string())
        .update()
        .await
        .unwrap();

    // A rollout that failed on its own keeps its turn, so its retries still end in a pause.
    let busy = latest().await;
    let mut failed = busy.clone();
    for attempt in &mut failed.attempts {
        attempt.error_code = "role.converge_failed".into();
    }
    db::transaction(async |_| save(&failed).await)
        .await
        .unwrap();
    assert!(matches!(
        check(&app_state, HUB, Some(NEXT), Some(AGENT)).await,
        Work::RetryFleet(_)
    ));
    db::transaction(async |_| save(&busy).await).await.unwrap();

    let Work::Hub(release) = check(&app_state, HUB, Some(NEXT), Some(AGENT)).await else {
        panic!("a waiting hand-over must not hold a newer Hub release");
    };
    verify(release).await;
    // The new Hub brings its own hand-over to every node, canary first.
    let Work::Fleet(admitted) = check(&app_state, NEXT, None, Some(AGENT)).await else {
        panic!("the newer Hub hands over");
    };
    assert_eq!(
        admitted.operation.input["nodes"],
        json!(["prod1", "db", "web"])
    );
    assert_eq!(latest().await.hub_sha, NEXT);
}

/// A hand-over that failed for real and then met a busy node keeps its turn and its history, so its retries still run
/// out and pause.
#[laravel::test(app = testing)]
async fn a_busy_retry_never_hides_an_earlier_failure_from_a_newer_hub_release(app: Application) {
    let base = hub_state(&app).await;
    let app_state = scripted(
        &base,
        &script(&[(
            "prod1",
            &[
                Swap::Fail("role.converge_failed"),
                Swap::Busy(Some(ACTIVE_ORDERS)),
                Swap::Fail("role.converge_failed"),
                Swap::Fail("role.converge_failed"),
            ],
        )]),
    );
    fleet_of_three(&app_state).await;
    let Work::Hub(release) = check(&app_state, ORIGINAL, Some(HUB), None).await else {
        panic!("first Hub release");
    };
    verify(release).await;
    db::sql("UPDATE hub_fleet_rollout SET last_rolled_out_hub_sha = ?1 WHERE id = 1")
        .unwrap()
        .bind(ORIGINAL)
        .update()
        .await
        .unwrap();

    for attempts in 1..=3 {
        let work = check(&app_state, HUB, Some(NEXT), Some(AGENT)).await;
        run_fleet(&app_state, work, db::Status::Failed).await;
        let deferred = latest().await;
        assert_eq!(deferred.status, Status::Deferred);
        assert_eq!(deferred.attempts.len(), attempts);
        // Neither while it waits for its retry, nor while its nodes are held.
        assert!(matches!(
            check(&app_state, HUB, Some(NEXT), Some(AGENT)).await,
            Work::RetryFleet(_)
        ));
        let mut held = deferred.clone();
        held.status = Status::Busy;
        db::transaction(async |_| save(&held).await).await.unwrap();
        assert!(!state().await.unwrap().waits_for_nodes(HUB));
        db::transaction(async |_| save(&deferred).await)
            .await
            .unwrap();
        make_due().await;
    }
    let work = check(&app_state, HUB, Some(NEXT), Some(AGENT)).await;
    run_fleet(&app_state, work, db::Status::Failed).await;
    let exhausted = latest().await;
    assert_eq!(exhausted.status, Status::Failed);
    assert_eq!(exhausted.hub_sha, HUB);
    assert_eq!(exhausted.attempts.len(), 4);
    assert!(paused().await);
}

/// Neither an ordinary Hub release nor one that heals a failed rollout starts under an open converge.
#[laravel::test(app = testing)]
async fn no_automatic_hub_release_starts_under_an_open_converge(app: Application) {
    record_serving().await;
    let app_state = hub_state(&app).await;
    change(Change::Enable).await.unwrap();
    node(&app_state, "prod1", &[], true).await;
    let end = async |id: Uuid| {
        db::sql("UPDATE operations SET status = 'succeeded' WHERE id = ?1")
            .unwrap()
            .bind(id.to_string())
            .update()
            .await
            .unwrap();
    };
    for heals in [false, true] {
        if heals {
            db::transaction(async |_| {
                super::super::pause_fleet(ORIGINAL, Some("role.converge_failed")).await
            })
            .await
            .unwrap();
        }
        for status in ["queued", "running"] {
            let open = operations::record("prod1", action::NODE_CONVERGE, json!({}))
                .await
                .unwrap();
            db::sql("UPDATE operations SET status = ?2 WHERE id = ?1")
                .unwrap()
                .bind(open.id.to_string())
                .bind(status)
                .update()
                .await
                .unwrap();
            let work = check(&app_state, ORIGINAL, Some(HUB), None).await;
            assert!(
                matches!(work, Work::WaitForFleet(id) if id == open.id),
                "{status}: {work:?}"
            );
            assert!(!hub_release::records::active().await.unwrap());
            assert_eq!(paused().await, heals, "the pause stays until the release");
            end(open.id).await;
        }
        // A Mac that is away keeps its queued template refresh; that must not hold releases for as long.
        let template = operations::record(
            "prod1",
            action::NODE_CONVERGE,
            json!({"provider_template": {"name": "base"}}),
        )
        .await
        .unwrap();
        db::sql("UPDATE operations SET status = 'queued' WHERE id = ?1")
            .unwrap()
            .bind(template.id.to_string())
            .update()
            .await
            .unwrap();
        let work = check(&app_state, ORIGINAL, Some(HUB), None).await;
        let Work::Hub(mut release) = work else {
            panic!("the release starts once the converge ended, got {work:?}");
        };
        assert!(!paused().await);
        end(template.id).await;
        let failed = ResultRecord::failed("test", "try the same commit again".into());
        hub_release::finish_hub_release(&mut release, Ok(json!(failed)))
            .await
            .unwrap();
        db::sql("DELETE FROM hub_releases")
            .unwrap()
            .delete()
            .await
            .unwrap();
        change(Change::Resume).await.unwrap();
    }
}

async fn register_baseline_mac(app_state: &AppState, name: &str) {
    mac(app_state, name, true).await;
    let now = Utc::now();
    let t = tool(name).await;
    let release = test_origin().pin(
        TRUSTED_BASELINE_SIGNER_COMMIT,
        Platform::DarwinArm64,
        TRUSTED_BASELINE_SIGNER_TARBALL_SHA256.into(),
    );
    tools::set_intent(
        t.id,
        Some(TRUSTED_BASELINE_SIGNER_COMMIT),
        None,
        Some(&release),
        "installed",
        now,
    )
    .await
    .unwrap();
    tools::set_installed(
        t.id,
        Some(TRUSTED_BASELINE_SIGNER_COMMIT),
        Some(TRUSTED_BASELINE_SIGNER_BINARY_SHA256),
        now,
    )
    .await
    .unwrap();
    let mut hb = app_state.presence.online_agent(name).unwrap();
    hb.runtime_version = Some(TRUSTED_BASELINE_SIGNER_COMMIT.into());
    hb.sha256 = Some(TRUSTED_BASELINE_SIGNER_BINARY_SHA256.into());
    app_state.presence.test_put_agent(name, hb, now);
    if name == SIGNING_HOST {
        app_state.node_states.record_known_roles(
            name,
            KnownRoles {
                known_roles: None,
                capabilities: vec![MACOS_APP_SIGN_CAPABILITY.into()],
                apple_signing_team_id: Some(TRUSTED_TEAM_ID.into()),
                apple_signing_targets: Vec::new(),
                app_install_targets: Vec::new(),
                ios_delivery_targets: Default::default(),
            },
        );
    }
}

fn darwin_not_ready_err(reason: &'static str, retryable: bool) -> crate::api::ApiError {
    crate::api::ApiError::conflict(
        DARWIN_ASSET_NOT_READY,
        "No verified retained signed macOS agent build is ready for this commit.",
    )
    .with_details(json!({
        "platform": Platform::DarwinArm64.as_str(),
        "reason": reason,
        "retryable": retryable,
    }))
}

async fn count_tool_updates(node_name: &str, sha: &str) -> usize {
    db::sql(
        "SELECT count(*)
         FROM operations
         WHERE node = (SELECT id FROM nodes WHERE name = ?1)
           AND kind = ?2
           AND json_extract(params, '$.desired_version') = ?3",
    )
    .unwrap()
    .bind(node_name)
    .bind(operations::tools::UPDATE)
    .bind(sha)
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap_or(0) as usize
}

async fn latest_tool_update(node_name: &str, sha: &str) -> Operation {
    let id: String = db::sql(
        "SELECT id
         FROM operations
         WHERE node = (SELECT id FROM nodes WHERE name = ?1)
           AND kind = ?2
           AND json_extract(params, '$.desired_version') = ?3
         ORDER BY rowid DESC
         LIMIT 1",
    )
    .unwrap()
    .bind(node_name)
    .bind(operations::tools::UPDATE)
    .bind(sha)
    .scalar()
    .await
    .unwrap()
    .expect("expected tool.update operation");
    db::get_operation(Uuid::parse_str(&id).unwrap())
        .await
        .unwrap()
        .expect("operation row")
}

#[laravel::test(app = testing_with_darwin_origin)]
async fn darwin_not_ready_blocks_every_platform_without_pausing_then_rechecks_after_signing(
    app: Application,
) {
    record_serving().await;
    let app_state = hub_state(&app).await;
    change(Change::Enable).await.unwrap();
    register_baseline_mac(&app_state, CANARY_MAC_HOST).await;
    register_baseline_mac(&app_state, SIGNING_HOST).await;

    // 1. DARWIN_ASSET_NOT_READY (retryable=true): no macOS pin moves, nothing pauses, and signing
    //    reconciles for the target commit.
    let signed_for = Mutex::new(None);
    let work = tick_with_signing(
        &app_state,
        || Some(HUB.to_owned()),
        async |_, _| {
            Ok(Inspection {
                head: AGENT.into(),
                green: None,
            })
        },
        async |_| Ok(Some(AGENT.into())),
        async |sha, platform| match platform {
            Platform::DarwinArm64 => Err(darwin_not_ready_err("missing", true)),
            Platform::LinuxX86_64 | Platform::LinuxAarch64 => {
                Ok(platform_resolved_pin(&sha, platform))
            }
        },
        async |_| Ok(MigrationEligibility::Eligible),
        async |target, _| {
            *signed_for.lock().unwrap() = Some(target);
            Ok(macos_auto::ReconcileOutcome::Idle)
        },
        async |_, _| Ok(ios_auto::IosDeliveryReconcileOutcome::idle()),
    )
    .await
    .unwrap();
    assert!(!matches!(work, Work::Fleet(_)), "{work:?}");
    assert_eq!(
        signed_for.into_inner().unwrap(),
        Some(Some(AGENT.to_owned()))
    );
    assert!(!super::super::is_paused().await.unwrap());
    assert_eq!(
        tool(CANARY_MAC_HOST).await.desired_version.as_deref(),
        Some(TRUSTED_BASELINE_SIGNER_COMMIT)
    );
    assert_eq!(
        tool(SIGNING_HOST).await.desired_version.as_deref(),
        Some(TRUSTED_BASELINE_SIGNER_COMMIT)
    );

    // 2. Darwin still not ready -> signing runs and returns RecheckFleet
    //    -> automation explicitly returns Work::Recheck so Darwin immediately rolls out!
    let signing_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let signing_ran_cb = Arc::clone(&signing_ran);
    let work = tick_with_signing(
        &app_state,
        || Some(HUB.to_owned()),
        async |_, _| {
            Ok(Inspection {
                head: AGENT.into(),
                green: None,
            })
        },
        async |_| Ok(Some(AGENT.into())),
        async |_, platform| {
            assert_eq!(platform, Platform::DarwinArm64);
            Err(darwin_not_ready_err("missing", true))
        },
        async |_| Ok(MigrationEligibility::Eligible),
        async move |_, _| {
            signing_ran_cb.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(macos_auto::ReconcileOutcome::RecheckFleet)
        },
        async |_, _| Ok(ios_auto::IosDeliveryReconcileOutcome::idle()),
    )
    .await
    .unwrap();
    assert!(signing_ran.load(std::sync::atomic::Ordering::SeqCst));
    assert!(
        matches!(work, Work::Recheck),
        "expected Work::Recheck after Darwin Agent signing, got {work:?}"
    );
    assert!(!super::super::is_paused().await.unwrap());

    // 3. Non-retryable DARWIN_ASSET_NOT_READY (corrupt, retryable=false) defers cleanly with Idle.
    let work = tick_with_signing(
        &app_state,
        || Some(HUB.to_owned()),
        async |_, _| {
            Ok(Inspection {
                head: AGENT.into(),
                green: None,
            })
        },
        async |_| Ok(Some(AGENT.into())),
        async |_, _| Err(darwin_not_ready_err("corrupt", false)),
        async |_| Ok(MigrationEligibility::Eligible),
        async |_, _| Ok(macos_auto::ReconcileOutcome::Idle),
        async |_, _| Ok(ios_auto::IosDeliveryReconcileOutcome::idle()),
    )
    .await
    .unwrap();
    assert!(matches!(work, Work::Idle));
    assert!(!super::super::is_paused().await.unwrap());

    // 4. Pre-migration commit (MigrationEligibility::Ineligible) MUST NOT install onto unmigrated Macs.
    let work = tick_with_signing(
        &app_state,
        || Some(HUB.to_owned()),
        async |_, _| {
            Ok(Inspection {
                head: AGENT.into(),
                green: None,
            })
        },
        async |_| Ok(Some(AGENT.into())),
        async |sha, platform| Ok(platform_resolved_pin(&sha, platform)),
        async |_| Ok(MigrationEligibility::Ineligible),
        async |_, _| Ok(macos_auto::ReconcileOutcome::Idle),
        async |_, _| Ok(ios_auto::IosDeliveryReconcileOutcome::idle()),
    )
    .await
    .unwrap();
    assert_eq!(count_tool_updates(CANARY_MAC_HOST, AGENT).await, 0);
    assert_eq!(count_tool_updates(SIGNING_HOST, AGENT).await, 0);
    assert!(matches!(
        work,
        Work::WaitForMacosRollout { .. } | Work::Idle
    ));

    // 5. Transient GitHub ancestry error (MigrationEligibility::RetryableError) MUST defer safely
    //    with a retry deadline, never falling into permanent Idle.
    let work = tick_with_signing(
        &app_state,
        || Some(HUB.to_owned()),
        async |_, _| {
            Ok(Inspection {
                head: AGENT.into(),
                green: None,
            })
        },
        async |_| Ok(Some(AGENT.into())),
        async |sha, platform| Ok(platform_resolved_pin(&sha, platform)),
        async |_| Ok(MigrationEligibility::RetryableError),
        async |_, _| Ok(macos_auto::ReconcileOutcome::Idle),
        async |_, _| Ok(ios_auto::IosDeliveryReconcileOutcome::idle()),
    )
    .await
    .unwrap();
    assert_eq!(count_tool_updates(CANARY_MAC_HOST, AGENT).await, 0);
    assert_eq!(count_tool_updates(SIGNING_HOST, AGENT).await, 0);
    assert!(
        matches!(
            work,
            Work::WaitForMacosRollout {
                deadline: Some(_),
                ..
            }
        ),
        "transient eligibility failure must defer with retry deadline, got {work:?}"
    );
}

#[laravel::test(app = testing_with_darwin_origin)]
async fn initial_two_pass_migration_sequences_nick_before_mini_and_subsequent_upgrades_direct(
    app: Application,
) {
    with_test_canary_mac_nodes(&[CANARY_MAC_HOST], async {
        use std::collections::HashMap;

        record_serving().await;
        let app_state = hub_state(&app).await;
        change(Change::Enable).await.unwrap();

        // Scripted fake macOS agent tracking per-node layout (versioned vs fixed live path).
        #[derive(Default)]
        struct MacSim {
            version: String,
            fixed_live: bool,
        }
        let sims: Arc<Mutex<HashMap<String, MacSim>>> = Arc::new(Mutex::new(HashMap::from([
            (
                CANARY_MAC_HOST.into(),
                MacSim {
                    version: TRUSTED_BASELINE_SIGNER_COMMIT.into(),
                    fixed_live: false,
                },
            ),
            (
                SIGNING_HOST.into(),
                MacSim {
                    version: TRUSTED_BASELINE_SIGNER_COMMIT.into(),
                    fixed_live: false,
                },
            ),
        ])));
        let presence_for_agent = app_state.presence.clone();
        let sims_cb = Arc::clone(&sims);
        let agent = crate::bus::fake::Agent::new_with_node(move |node_name, kind, params| {
            if kind != action::TOOL_UPDATE {
                return Ok(json!({"roles": {}}));
            }
            let target_version = params["desired_version"].as_str().unwrap().to_owned();
            let source_sha256 = params["release"]["sha256"].as_str().unwrap().to_owned();
            let binary_sha256 = if target_version == AGENT {
                DARWIN_BINARY_DIGEST
            } else {
                DARWIN_NEXT_BINARY_DIGEST
            };
            let mut map = sims_cb.lock().unwrap();
            let sim = map.get_mut(node_name).expect("registered simulated mac");

            if sim.version == target_version && sim.fixed_live {
                return Ok(json!({
                    "package": tools::AGENT_PACKAGE,
                    "manager": tools::AGENT_MANAGER,
                    "status": "installed",
                    "outcome": "unchanged",
                    "installed_version": target_version,
                    "desired_version": target_version,
                    "source_sha256": source_sha256,
                    "binary_sha256": binary_sha256,
                }));
            }

            let install_id = Uuid::new_v4();
            let previous = sim.version.clone();
            if sim.version == TRUSTED_BASELINE_SIGNER_COMMIT {
                // Pass 1 (old 13e0444d helper): lands on versioned path!
                sim.version = target_version.clone();
                sim.fixed_live = false;
            } else {
                // Pass 2 (migration-capable binary) or subsequent direct upgrade: lands on fixed live path!
                sim.version = target_version.clone();
                sim.fixed_live = true;
            }
            let mut hb = presence_for_agent
                .online_agent(node_name)
                .expect("mac online");
            hb.runtime_version = Some(target_version.clone());
            hb.sha256 = Some(binary_sha256.into());
            hb.install = Some(orbit_proto::InstallRecord {
                id: install_id,
                version: target_version.clone(),
                previous,
                outcome: InstallOutcome::Installed,
                error: None,
                error_code: None,
                busy_reason: None,
                at: Utc::now(),
            });
            presence_for_agent.test_put_agent(node_name, hb, Utc::now());

            Ok(json!({
                "package": tools::AGENT_PACKAGE,
                "manager": tools::AGENT_MANAGER,
                "status": "swapping",
                "outcome": "applied",
                "install_id": install_id,
                "installed_version": target_version,
                "desired_version": target_version,
                "source_sha256": source_sha256,
            }))
        });
        let mut app_state = (*app_state).clone();
        app_state.bus = Arc::new(
            crate::bus::Bus::new(app_state.nats.clone(), &app_state.subject_prefix)
                .with_agent(agent),
        );

        register_baseline_mac(&app_state, CANARY_MAC_HOST).await;
        register_baseline_mac(&app_state, SIGNING_HOST).await;

        let run_tick = |target_sha: &'static str| {
            let gw = app_state.clone();
            async move {
                tick_with_signing(
                    &gw,
                    || Some(HUB.to_owned()),
                    async |_, _| {
                        Ok(Inspection {
                            head: target_sha.into(),
                            green: None,
                        })
                    },
                    async |_| Ok(Some(target_sha.into())),
                    async |sha, platform| {
                        let (tarball, binary) = if sha == AGENT {
                            (DIGEST, DARWIN_BINARY_DIGEST)
                        } else {
                            (DARWIN_NEXT_TARBALL_DIGEST, DARWIN_NEXT_BINARY_DIGEST)
                        };
                        let release = test_origin().pin(&sha, platform, tarball.into());
                        Ok(match platform {
                            Platform::LinuxX86_64 | Platform::LinuxAarch64 => {
                                ResolvedPin::linux(release)
                            }
                            Platform::DarwinArm64 => ResolvedPin::darwin(release, binary.into()),
                        })
                    },
                    async |_| Ok(MigrationEligibility::Eligible),
                    async |_, _| Ok(macos_auto::ReconcileOutcome::Idle),
                    async |_, _| Ok(ios_auto::IosDeliveryReconcileOutcome::idle()),
                )
                .await
                .unwrap()
            }
        };

        // Tick 1: nick runs Pass 1 (13e0444d -> versioned AGENT); mini is NOT touched!
        let w = run_tick(AGENT).await;
        assert!(matches!(w, Work::WaitForMacosRollout { .. }));
        assert_eq!(count_tool_updates(CANARY_MAC_HOST, AGENT).await, 1);
        assert_eq!(count_tool_updates(SIGNING_HOST, AGENT).await, 0);
        let nick_p1 = latest_tool_update(CANARY_MAC_HOST, AGENT).await;
        let nick_p1 = operations::wait_settled(&app_state, nick_p1.id, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(nick_p1.status, db::Status::Succeeded);
        assert!(
            !has_completed_fixed_path_migration(CANARY_MAC_HOST)
                .await
                .unwrap()
        );

        // Tick 2: nick runs Pass 2 (second idempotent same signed SHA+pin -> fixed live path); mini STILL not touched!
        let w = run_tick(AGENT).await;
        assert!(matches!(w, Work::WaitForMacosRollout { .. }));
        assert_eq!(count_tool_updates(CANARY_MAC_HOST, AGENT).await, 2);
        assert_eq!(count_tool_updates(SIGNING_HOST, AGENT).await, 0);
        let nick_p2 = latest_tool_update(CANARY_MAC_HOST, AGENT).await;
        let nick_p2 = operations::wait_settled(&app_state, nick_p2.id, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(nick_p2.status, db::Status::Succeeded);

        // Tick 3: nick migration settles durably -> NOW mini starts Pass 1!
        let w = run_tick(AGENT).await;
        assert!(matches!(w, Work::WaitForMacosRollout { .. }));
        assert!(
            has_completed_fixed_path_migration(CANARY_MAC_HOST)
                .await
                .unwrap()
        );
        assert_eq!(count_tool_updates(CANARY_MAC_HOST, AGENT).await, 2);
        assert_eq!(count_tool_updates(SIGNING_HOST, AGENT).await, 1);
        let mini_p1 = latest_tool_update(SIGNING_HOST, AGENT).await;
        let mini_p1 = operations::wait_settled(&app_state, mini_p1.id, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(mini_p1.status, db::Status::Succeeded);
        assert!(
            !has_completed_fixed_path_migration(SIGNING_HOST)
                .await
                .unwrap()
        );

        // Tick 4: mini runs Pass 2!
        let w = run_tick(AGENT).await;
        assert!(matches!(w, Work::WaitForMacosRollout { .. }));
        assert_eq!(count_tool_updates(SIGNING_HOST, AGENT).await, 2);
        let mini_p2 = latest_tool_update(SIGNING_HOST, AGENT).await;
        let mini_p2 = operations::wait_settled(&app_state, mini_p2.id, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(mini_p2.status, db::Status::Succeeded);

        // Tick 5 & Tick 6: mini migration settles durably -> Idle, ZERO loops!
        assert!(matches!(run_tick(AGENT).await, Work::Idle));
        assert!(
            has_completed_fixed_path_migration(SIGNING_HOST)
                .await
                .unwrap()
        );
        assert!(matches!(run_tick(AGENT).await, Work::Idle));
        assert_eq!(count_tool_updates(CANARY_MAC_HOST, AGENT).await, 2);
        assert_eq!(count_tool_updates(SIGNING_HOST, AGENT).await, 2);

        // Subsequent upgrade NEXT: nick upgrades DIRECTLY in 1 pass, then mini upgrades DIRECTLY in 1 pass!
        let w = run_tick(NEXT).await;
        assert!(matches!(w, Work::WaitForMacosRollout { .. }));
        assert_eq!(count_tool_updates(CANARY_MAC_HOST, NEXT).await, 1);
        assert_eq!(count_tool_updates(SIGNING_HOST, NEXT).await, 0);
        let nick_next = latest_tool_update(CANARY_MAC_HOST, NEXT).await;
        assert_eq!(
            operations::wait_settled(&app_state, nick_next.id, Duration::from_secs(10))
                .await
                .unwrap()
                .status,
            db::Status::Succeeded
        );

        let w = run_tick(NEXT).await;
        assert!(matches!(w, Work::WaitForMacosRollout { .. }));
        assert_eq!(count_tool_updates(CANARY_MAC_HOST, NEXT).await, 1);
        assert_eq!(count_tool_updates(SIGNING_HOST, NEXT).await, 1);
        let mini_next = latest_tool_update(SIGNING_HOST, NEXT).await;
        assert_eq!(
            operations::wait_settled(&app_state, mini_next.id, Duration::from_secs(10))
                .await
                .unwrap()
                .status,
            db::Status::Succeeded
        );

        // Both upgraded directly in 1 pass each -> Idle with zero extra updates!
        assert!(matches!(run_tick(NEXT).await, Work::Idle));
        assert_eq!(count_tool_updates(CANARY_MAC_HOST, NEXT).await, 1);
        assert_eq!(count_tool_updates(SIGNING_HOST, NEXT).await, 1);
    })
    .await;
}

#[laravel::test(app = testing_with_darwin_origin)]
async fn active_ci_polar_and_signing_work_defer_macos_swaps_until_clear(app: Application) {
    with_test_canary_mac_nodes(&[CANARY_MAC_HOST], async {
    record_serving().await;
    let app_state = hub_state(&app).await;
    change(Change::Enable).await.unwrap();
    register_baseline_mac(&app_state, CANARY_MAC_HOST).await;
    register_baseline_mac(&app_state, SIGNING_HOST).await;

    let run_tick = || {
        tick_with_signing(
            &app_state,
            || Some(HUB.to_owned()),
            async |_, _| {
                Ok(Inspection {
                    head: AGENT.into(),
                    green: None,
                })
            },
            async |_| Ok(Some(AGENT.into())),
            async |sha, platform| Ok(platform_resolved_pin(&sha, platform)),
            async |_| Ok(MigrationEligibility::Eligible),
            async |_, _| Ok(macos_auto::ReconcileOutcome::Idle),
            async |_, _| Ok(ios_auto::IosDeliveryReconcileOutcome::idle()),
        )
    };

    // 1. Active CI Scale Set lock on nick -> defers both nick and mini cleanly.
    let ci_claim = app_state
        .locks
        .try_claim([Key::new(
            ResourceKind::CiScaleSet,
            format!("node:{CANARY_MAC_HOST}"),
        )])
        .unwrap();
    let w = run_tick().await.unwrap();
    assert!(matches!(w, Work::WaitForMacosRollout { .. }));
    assert_eq!(count_tool_updates(CANARY_MAC_HOST, AGENT).await, 0);
    assert_eq!(count_tool_updates(SIGNING_HOST, AGENT).await, 0);
    drop(ci_claim);

    // 2. Active iOS delivery lock on canary -> defers both canary and signer cleanly.
    let ios_delivery_claim = app_state
        .locks
        .try_claim([crate::hub_release::ios_delivery::delivery_lock_key(
            CANARY_MAC_HOST,
        )])
        .unwrap();
    let w = run_tick().await.unwrap();
    assert!(matches!(w, Work::WaitForMacosRollout { .. }));
    assert_eq!(count_tool_updates(CANARY_MAC_HOST, AGENT).await, 0);
    assert_eq!(count_tool_updates(SIGNING_HOST, AGENT).await, 0);
    drop(ios_delivery_claim);

    // 3. Mark nick healthy, confirmed, and migrated on AGENT; hold MacosSigning lock on mini
    //    -> mini MUST NOT swap during active signing!
    let now = Utc::now();
    let nick_tool = tool(CANARY_MAC_HOST).await;
    let signed_pin = platform_pin(AGENT, Platform::DarwinArm64);
    tools::set_intent(
        nick_tool.id,
        Some(AGENT),
        None,
        Some(&signed_pin),
        "installed",
        now,
    )
    .await
    .unwrap();
    tools::set_installed(nick_tool.id, Some(AGENT), Some(DARWIN_BINARY_DIGEST), now)
        .await
        .unwrap();
    let mut nick_hb = app_state.presence.online_agent(CANARY_MAC_HOST).unwrap();
    nick_hb.runtime_version = Some(AGENT.into());
    nick_hb.sha256 = Some(DARWIN_BINARY_DIGEST.into());
    app_state
        .presence
        .test_put_agent(CANARY_MAC_HOST, nick_hb, now);
    let mut nick_mig_op = operations::record(
        CANARY_MAC_HOST,
        operations::tools::UPDATE,
        json!({"manager": tools::AGENT_MANAGER, "package": tools::AGENT_PACKAGE, "desired_version": AGENT}),
    )
    .await
    .unwrap();
    nick_mig_op.status = db::Status::Succeeded;
    nick_mig_op.finished_at = Some(now);
    db::finish_operation(&nick_mig_op).await.unwrap();
    record_migrated_audit_if_new(
        CANARY_MAC_HOST,
        AGENT,
        nick_mig_op.id,
        json!({"outcome": "migrated", "node": CANARY_MAC_HOST, "source_commit": AGENT}),
    )
    .await
    .unwrap();

    let signing_claim = app_state
        .locks
        .try_claim([Key::new(ResourceKind::MacosSigning, SIGNING_HOST)])
        .unwrap();
    let w = run_tick().await.unwrap();
    assert!(matches!(w, Work::WaitForMacosRollout { .. }));
    assert_eq!(count_tool_updates(SIGNING_HOST, AGENT).await, 0);
    drop(signing_claim);
    })
    .await;
}

/// Regression test for the iOS delivery <-> macOS `orbit-agent` update deadlock:
/// - An open `macos.ios_delivery` Operation waiting in backoff (without holding
///   `delivery_lock_key` or `delivery_node_lock_key`) must NOT make `macos_node_busy` return true
///   or block `tool.update` on the canary or signer.
/// - The SAME open `macos.ios_delivery` Operation while holding `delivery_lock_key` /
///   `delivery_node_lock_key` (actively dispatching a phase) MUST block `tool.update`.
/// - Other open operations targeting the canary (e.g. `macos.app_sign`) STILL block `tool.update`.
#[laravel::test(app = testing_with_darwin_origin)]
async fn unlocked_waiting_ios_delivery_op_allows_macos_update_while_locked_blocks(
    app: Application,
) {
    with_test_canary_mac_nodes(&[CANARY_MAC_HOST], async {
    use crate::hub_release::ios_delivery::{delivery_lock_key, delivery_node_lock_key};

    record_serving().await;
    let app_state = hub_state(&app).await;
    change(Change::Enable).await.unwrap();
    register_baseline_mac(&app_state, CANARY_MAC_HOST).await;
    register_baseline_mac(&app_state, SIGNING_HOST).await;

    let run_tick = || {
        tick_with_signing(
            &app_state,
            || Some(HUB.to_owned()),
            async |_, _| {
                Ok(Inspection {
                    head: AGENT.into(),
                    green: None,
                })
            },
            async |_| Ok(Some(AGENT.into())),
            async |sha, platform| Ok(platform_resolved_pin(&sha, platform)),
            async |_| Ok(MigrationEligibility::Eligible),
            async |_, _| Ok(macos_auto::ReconcileOutcome::Idle),
            async |_, _| Ok(ios_auto::IosDeliveryReconcileOutcome::idle()),
        )
    };

    // Seed an open `running` macos.ios_delivery Operation on the canary Mac, simulating waiting in
    // backoff between attempts (locks intentionally released so the host can update orbit-agent).
    let delivery_op = operations::record(
        CANARY_MAC_HOST,
        operations::kinds::MACOS_IOS_DELIVERY,
        json!({
            "pipeline_id": "acme-ios",
            "target_id": "acme-ios",
            "device_alias": "primary-phone",
            "repository": "acme/mobile-app",
            "release_id": format!("acme-ios-{AGENT}"),
            "source_commit": AGENT,
            "ci_run_id": 900,
            "ci_run_attempt": 1,
            "ci_artifact_id": 4001,
            "idempotency_key": format!("auto:ios:acme-ios:{AGENT}"),
            "target_agent_sha": AGENT,
        }),
    )
    .await
    .unwrap();
    assert_eq!(delivery_op.status, db::Status::Running);

    // 1. Actively locked iOS delivery dispatch MUST block `macos_node_busy` and `tool.update`.
    let active_delivery_locks = app_state
        .locks
        .try_claim([
            delivery_lock_key(CANARY_MAC_HOST),
            delivery_node_lock_key(CANARY_MAC_HOST).await.unwrap(),
        ])
        .unwrap();
    assert!(
        macos_node_busy(&app_state, CANARY_MAC_HOST, NodeLockCheck::Include)
            .await
            .unwrap()
    );
    assert!(
        macos_node_busy(&app_state, CANARY_MAC_HOST, NodeLockCheck::AlreadyHeld)
            .await
            .unwrap()
    );
    let w = run_tick().await.unwrap();
    assert!(matches!(w, Work::WaitForMacosRollout { .. }));
    assert_eq!(count_tool_updates(CANARY_MAC_HOST, AGENT).await, 0);
    assert_eq!(count_tool_updates(SIGNING_HOST, AGENT).await, 0);
    drop(active_delivery_locks);

    // 2. With delivery locks released (op still open/running in DB), the canary is NOT busy and
    //    MUST admit `tool.update` without deadlock.
    assert!(
        !macos_node_busy(&app_state, CANARY_MAC_HOST, NodeLockCheck::Include)
            .await
            .unwrap()
    );
    assert!(
        !macos_node_busy(&app_state, CANARY_MAC_HOST, NodeLockCheck::AlreadyHeld)
            .await
            .unwrap()
    );
    let w = run_tick().await.unwrap();
    assert!(matches!(w, Work::WaitForMacosRollout { .. }));
    assert_eq!(count_tool_updates(CANARY_MAC_HOST, AGENT).await, 1);

    // Wait for the spawned `tool.update` on `nick` to settle and release its `Node` lock, then
    // mark `nick` healthy, confirmed, and migrated while the unlocked Polar op is STILL open in
    // DB -> `mini` MUST proceed and not be blocked by `nick`'s waiting Polar op.
    let nick_update = latest_tool_update(CANARY_MAC_HOST, AGENT).await;
    let _ = operations::wait_settled(&app_state, nick_update.id, Duration::from_secs(10))
        .await
        .unwrap();
    let mut releases = app_state.locks.releases(None);
    while app_state
        .locks
        .held(&orbit_hub_core::testing::node_lock(CANARY_MAC_HOST).await)
    {
        if !releases.next().await {
            break;
        }
    }
    let now = Utc::now();
    let nick_tool = tool(CANARY_MAC_HOST).await;
    let signed_pin = platform_pin(AGENT, Platform::DarwinArm64);
    tools::set_intent(
        nick_tool.id,
        Some(AGENT),
        None,
        Some(&signed_pin),
        "installed",
        now,
    )
    .await
    .unwrap();
    tools::set_installed(nick_tool.id, Some(AGENT), Some(DARWIN_BINARY_DIGEST), now)
        .await
        .unwrap();
    let mut nick_hb = app_state.presence.online_agent(CANARY_MAC_HOST).unwrap();
    nick_hb.runtime_version = Some(AGENT.into());
    nick_hb.sha256 = Some(DARWIN_BINARY_DIGEST.into());
    app_state
        .presence
        .test_put_agent(CANARY_MAC_HOST, nick_hb, now);
    let mut nick_mig_op = operations::record(
        CANARY_MAC_HOST,
        operations::tools::UPDATE,
        json!({"manager": tools::AGENT_MANAGER, "package": tools::AGENT_PACKAGE, "desired_version": AGENT}),
    )
    .await
    .unwrap();
    nick_mig_op.status = db::Status::Succeeded;
    nick_mig_op.finished_at = Some(now);
    db::finish_operation(&nick_mig_op).await.unwrap();
    record_migrated_audit_if_new(
        CANARY_MAC_HOST,
        AGENT,
        nick_mig_op.id,
        json!({"outcome": "migrated", "node": CANARY_MAC_HOST, "source_commit": AGENT}),
    )
    .await
    .unwrap();

    let w = run_tick().await.unwrap();
    assert!(matches!(w, Work::WaitForMacosRollout { .. }));
    assert_eq!(
        count_tool_updates(SIGNING_HOST, AGENT).await,
        1,
        "mini must not stall behind an unlocked waiting Polar op on nick"
    );

    // 3. Any other open operation targeting `nick` (e.g. a non-Polar op) STILL marks `nick` busy.
    let other_op = operations::record(CANARY_MAC_HOST, "action", json!({"kind": "ping"}))
        .await
        .unwrap();
    assert!(
        macos_node_busy(&app_state, CANARY_MAC_HOST, NodeLockCheck::Include)
            .await
            .unwrap()
    );
    let mut done_other = other_op;
    done_other.status = db::Status::Succeeded;
    done_other.finished_at = Some(Utc::now());
    db::finish_operation(&done_other).await.unwrap();

    // 4. A Mac template refresh that waits, for its turn or then for the Mac's tasks to end, leaves `nick` free. It
    // counts from the step it records just before its order.
    let mut refresh = operations::record_waiting(
        CANARY_MAC_HOST,
        operations::kind::NODE_CONVERGE,
        json!({"provider_template": {"name": "base"}}),
    )
    .await
    .unwrap();
    for (turn, sending) in [(false, false), (true, false), (true, true)] {
        if sending {
            let step = operations::kinds::PROVIDER_TEMPLATE_DISPATCH;
            db::put_operation_step(refresh.id, step, &json!({}), Utc::now())
                .await
                .unwrap();
        } else if turn {
            assert!(db::claim_operation(refresh.id).await.unwrap());
        }
        for lock_check in [NodeLockCheck::Include, NodeLockCheck::AlreadyHeld] {
            assert_eq!(
                macos_node_busy(&app_state, CANARY_MAC_HOST, lock_check)
                    .await
                    .unwrap(),
                sending
            );
        }
    }
    refresh.status = db::Status::Failed;
    refresh.finished_at = Some(Utc::now());
    db::finish_operation(&refresh).await.unwrap();
    })
    .await;
}

#[laravel::test(app = testing_with_darwin_origin)]
async fn macos_migration_handles_restart_unified_retry_budget_manual_bypass_and_unchanged_live(
    app: Application,
) {
    record_serving().await;
    let app_state = hub_state(&app).await;
    change(Change::Enable).await.unwrap();
    register_baseline_mac(&app_state, CANARY_MAC_HOST).await;
    register_baseline_mac(&app_state, SIGNING_HOST).await;

    let now = Utc::now();
    let nick_tool = tool(CANARY_MAC_HOST).await;
    let signed_pin = platform_pin(AGENT, Platform::DarwinArm64);
    let baseline_pin = test_origin().pin(
        TRUSTED_BASELINE_SIGNER_COMMIT,
        Platform::DarwinArm64,
        TRUSTED_BASELINE_SIGNER_TARBALL_SHA256.into(),
    );
    let pass1_install_id = Uuid::new_v4();

    // Seed completed Pass 1 on nick (upgraded from 13e0444d baseline).
    let mut p1 = operations::record(
        CANARY_MAC_HOST,
        operations::tools::UPDATE,
        json!({
            "tool_id": nick_tool.id,
            "manager": tools::AGENT_MANAGER,
            "package": tools::AGENT_PACKAGE,
            "desired_version": AGENT,
            "previous": {
                "desired_version": TRUSTED_BASELINE_SIGNER_COMMIT,
                "installed_version": TRUSTED_BASELINE_SIGNER_COMMIT,
                "release": baseline_pin,
                "binary_sha256": TRUSTED_BASELINE_SIGNER_BINARY_SHA256,
            }
        }),
    )
    .await
    .unwrap();
    p1.status = db::Status::Succeeded;
    p1.finished_at = Some(now);
    p1.result = Some(json!({
        "status": "installed",
        "outcome": "applied",
        "install_id": pass1_install_id,
        "installed_version": AGENT,
        "source_sha256": DIGEST,
        "binary_sha256": DARWIN_BINARY_DIGEST,
    }));
    db::finish_operation(&p1).await.unwrap();
    tools::set_intent(
        nick_tool.id,
        Some(AGENT),
        None,
        Some(&signed_pin),
        "installed",
        now,
    )
    .await
    .unwrap();
    tools::set_installed(nick_tool.id, Some(AGENT), Some(DARWIN_BINARY_DIGEST), now)
        .await
        .unwrap();
    let mut nick_hb = app_state.presence.online_agent(CANARY_MAC_HOST).unwrap();
    nick_hb.runtime_version = Some(AGENT.into());
    nick_hb.sha256 = Some(DARWIN_BINARY_DIGEST.into());
    nick_hb.install = Some(orbit_proto::InstallRecord {
        id: pass1_install_id,
        version: AGENT.into(),
        previous: TRUSTED_BASELINE_SIGNER_COMMIT.into(),
        outcome: InstallOutcome::Installed,
        error: None,
        error_code: None,
        busy_reason: None,
        at: now,
    });
    app_state
        .presence
        .test_put_agent(CANARY_MAC_HOST, nick_hb.clone(), now);

    // 1. Manual bypass guard: even if Pass 1 succeeded for an Ineligible pre-migration commit,
    //    automation MUST defer without dispatching Pass 2 or marking nick migrated.
    let action = plan_macos_node_action(
        &app_state,
        &tool(CANARY_MAC_HOST).await,
        AGENT,
        DIGEST,
        DARWIN_BINARY_DIGEST,
        MigrationEligibility::Ineligible,
    )
    .await
    .unwrap();
    assert_eq!(action, MacosNodeAction::DeferredPreMigration);
    assert!(
        !has_completed_fixed_path_migration(CANARY_MAC_HOST)
            .await
            .unwrap()
    );

    // 2. Pass 2 fails with tool.agent_update_busy (lingering 13e0444d helper) -> bounded cooldown!
    let mut busy_p2 = operations::record(
        CANARY_MAC_HOST,
        operations::tools::UPDATE,
        json!({
            "tool_id": nick_tool.id,
            "manager": tools::AGENT_MANAGER,
            "package": tools::AGENT_PACKAGE,
            "desired_version": AGENT,
            "previous": {
                "desired_version": AGENT,
                "installed_version": AGENT,
                "release": signed_pin,
                "binary_sha256": DARWIN_BINARY_DIGEST,
            }
        }),
    )
    .await
    .unwrap();
    busy_p2.status = db::Status::Failed;
    busy_p2.error_code = Some("tool.agent_update_busy".into());
    busy_p2.finished_at = Some(Utc::now());
    db::finish_operation(&busy_p2).await.unwrap();
    tools::set_failed(nick_tool.id, "update", "tool.agent_update_busy", Utc::now())
        .await
        .unwrap();

    let action = plan_macos_node_action(
        &app_state,
        &tool(CANARY_MAC_HOST).await,
        AGENT,
        DIGEST,
        DARWIN_BINARY_DIGEST,
        MigrationEligibility::Eligible,
    )
    .await
    .unwrap();
    assert!(
        matches!(action, MacosNodeAction::RetryAfter(_)),
        "expected bounded cooldown after tool.agent_update_busy, got {action:?}"
    );

    // After cooldown elapses, Pass 2 is allowed to retry!
    let past = (Utc::now() - TimeDelta::seconds(10)).to_rfc3339();
    db::sql("UPDATE operations SET finished_at = ?1 WHERE id = ?2")
        .unwrap()
        .bind(&past)
        .bind(busy_p2.id.to_string())
        .update()
        .await
        .unwrap();
    let action = plan_macos_node_action(
        &app_state,
        &tool(CANARY_MAC_HOST).await,
        AGENT,
        DIGEST,
        DARWIN_BINARY_DIGEST,
        MigrationEligibility::Eligible,
    )
    .await
    .unwrap();
    assert_eq!(action, MacosNodeAction::DispatchUpdate { pass2: true });

    // 3. Capable signed agent's confirmed same-SHA same-pin Pass 2 returning `unchanged` with
    //    verified signed `binary_sha256` establishes live durably across restarts (zero legacy
    //    heuristics needed; `unchanged` on capable agent is only possible from verified live path).
    let mut pass2_unchanged = operations::record(
        CANARY_MAC_HOST,
        operations::tools::UPDATE,
        json!({
            "tool_id": nick_tool.id,
            "manager": tools::AGENT_MANAGER,
            "package": tools::AGENT_PACKAGE,
            "desired_version": AGENT,
            "previous": {
                "desired_version": AGENT,
                "installed_version": AGENT,
                "release": signed_pin,
                "binary_sha256": DARWIN_BINARY_DIGEST,
            }
        }),
    )
    .await
    .unwrap();
    pass2_unchanged.status = db::Status::Succeeded;
    pass2_unchanged.finished_at = Some(Utc::now());
    pass2_unchanged.result = Some(json!({
        "status": "installed",
        "outcome": "unchanged",
        "installed_version": AGENT,
        "source_sha256": DIGEST,
        "binary_sha256": DARWIN_BINARY_DIGEST,
    }));
    db::finish_operation(&pass2_unchanged).await.unwrap();
    tools::set_installed(
        nick_tool.id,
        Some(AGENT),
        Some(DARWIN_BINARY_DIGEST),
        Utc::now(),
    )
    .await
    .unwrap();

    // Even if Hub restarted before writing the migration audit, re-planning settles it durably.
    let action = plan_macos_node_action(
        &app_state,
        &tool(CANARY_MAC_HOST).await,
        AGENT,
        DIGEST,
        DARWIN_BINARY_DIGEST,
        MigrationEligibility::Eligible,
    )
    .await
    .unwrap();
    assert_eq!(action, MacosNodeAction::UpToDate);
    assert!(
        has_completed_fixed_path_migration(CANARY_MAC_HOST)
            .await
            .unwrap()
    );

    // 4. Interrupted Pass 1 leaves desired_version at target AGENT and status="failed":
    //    MUST cool down (no hot loop!), retry after cooldown, and share ONE retry budget across
    //    Pass 1 + Pass 2 attempts for (mini, AGENT)!
    let mini_tool = tool(SIGNING_HOST).await;
    let mut mp1_interrupted = operations::record(
        SIGNING_HOST,
        operations::tools::UPDATE,
        json!({
            "tool_id": mini_tool.id,
            "manager": tools::AGENT_MANAGER,
            "package": tools::AGENT_PACKAGE,
            "desired_version": AGENT,
            "previous": {
                "desired_version": TRUSTED_BASELINE_SIGNER_COMMIT,
                "installed_version": TRUSTED_BASELINE_SIGNER_COMMIT,
                "release": baseline_pin,
                "binary_sha256": TRUSTED_BASELINE_SIGNER_BINARY_SHA256,
            }
        }),
    )
    .await
    .unwrap();
    mp1_interrupted.status = db::Status::Failed;
    mp1_interrupted.error_code = Some("operation.interrupted".into());
    mp1_interrupted.finished_at = Some(Utc::now());
    db::finish_operation(&mp1_interrupted).await.unwrap();
    tools::set_intent(
        mini_tool.id,
        Some(AGENT),
        None,
        Some(&signed_pin),
        "updating",
        Utc::now(),
    )
    .await
    .unwrap();
    tools::set_failed(mini_tool.id, "update", "operation.interrupted", Utc::now())
        .await
        .unwrap();

    // Immediately after interrupted Pass 1: MUST return RetryAfter (no hot loop!).
    let action = plan_macos_node_action(
        &app_state,
        &tool(SIGNING_HOST).await,
        AGENT,
        DIGEST,
        DARWIN_BINARY_DIGEST,
        MigrationEligibility::Eligible,
    )
    .await
    .unwrap();
    assert!(
        matches!(action, MacosNodeAction::RetryAfter(_)),
        "interrupted Pass 1 must cool down instead of hot-looping, got {action:?}"
    );

    // After cooldown elapses: retries Pass 1 (pass2: false).
    let past = (Utc::now() - TimeDelta::seconds(10)).to_rfc3339();
    db::sql("UPDATE operations SET finished_at = ?1 WHERE id = ?2")
        .unwrap()
        .bind(&past)
        .bind(mp1_interrupted.id.to_string())
        .update()
        .await
        .unwrap();
    let action = plan_macos_node_action(
        &app_state,
        &tool(SIGNING_HOST).await,
        AGENT,
        DIGEST,
        DARWIN_BINARY_DIGEST,
        MigrationEligibility::Eligible,
    )
    .await
    .unwrap();
    assert_eq!(action, MacosNodeAction::DispatchUpdate { pass2: false });

    // Suppose Pass 1 retry succeeds (1 retry spent), then Pass 2 fails twice (2 + 1 = 3 total
    // retryable failures across Pass 1 + Pass 2) -> unified (node, sha) budget is exhausted -> Halted!
    let mut mp1_ok = operations::record(
        SIGNING_HOST,
        operations::tools::UPDATE,
        json!({
            "tool_id": mini_tool.id,
            "manager": tools::AGENT_MANAGER,
            "package": tools::AGENT_PACKAGE,
            "desired_version": AGENT,
            "previous": {
                "desired_version": TRUSTED_BASELINE_SIGNER_COMMIT,
                "installed_version": TRUSTED_BASELINE_SIGNER_COMMIT,
                "release": baseline_pin,
                "binary_sha256": TRUSTED_BASELINE_SIGNER_BINARY_SHA256,
            }
        }),
    )
    .await
    .unwrap();
    mp1_ok.status = db::Status::Succeeded;
    mp1_ok.finished_at = Some(Utc::now() - TimeDelta::seconds(10));
    mp1_ok.result = Some(json!({
        "status": "installed",
        "outcome": "applied",
        "installed_version": AGENT,
        "source_sha256": DIGEST,
        "binary_sha256": DARWIN_BINARY_DIGEST,
    }));
    db::finish_operation(&mp1_ok).await.unwrap();
    tools::set_installed(mini_tool.id, Some(AGENT), Some(DARWIN_BINARY_DIGEST), now)
        .await
        .unwrap();
    let mut mini_hb = app_state.presence.online_agent(SIGNING_HOST).unwrap();
    mini_hb.runtime_version = Some(AGENT.into());
    mini_hb.sha256 = Some(DARWIN_BINARY_DIGEST.into());
    app_state
        .presence
        .test_put_agent(SIGNING_HOST, mini_hb, now);

    for code in ["tool.agent_swap_unconfirmed", "operation.interrupted"] {
        let mut mp2_fail = operations::record(
            SIGNING_HOST,
            operations::tools::UPDATE,
            json!({
                "tool_id": mini_tool.id,
                "manager": tools::AGENT_MANAGER,
                "package": tools::AGENT_PACKAGE,
                "desired_version": AGENT,
                "previous": {
                    "desired_version": AGENT,
                    "installed_version": AGENT,
                    "release": signed_pin,
                    "binary_sha256": DARWIN_BINARY_DIGEST,
                }
            }),
        )
        .await
        .unwrap();
        mp2_fail.status = db::Status::Failed;
        mp2_fail.error_code = Some(code.into());
        mp2_fail.finished_at = Some(Utc::now() - TimeDelta::seconds(10));
        db::finish_operation(&mp2_fail).await.unwrap();
    }
    tools::set_failed(mini_tool.id, "update", "operation.interrupted", Utc::now())
        .await
        .unwrap();

    let action = plan_macos_node_action(
        &app_state,
        &tool(SIGNING_HOST).await,
        AGENT,
        DIGEST,
        DARWIN_BINARY_DIGEST,
        MigrationEligibility::Eligible,
    )
    .await
    .unwrap();
    assert_eq!(action, MacosNodeAction::Halted);
    assert!(
        !has_completed_fixed_path_migration(SIGNING_HOST)
            .await
            .unwrap()
    );

    // 5. Terminal failure (`tool.agent_health_check_failed`) on next commit halts without loops.
    let mut failed_next = operations::record(
        CANARY_MAC_HOST,
        operations::tools::UPDATE,
        json!({
            "tool_id": nick_tool.id,
            "manager": tools::AGENT_MANAGER,
            "package": tools::AGENT_PACKAGE,
            "desired_version": NEXT,
            "previous": {
                "desired_version": AGENT,
                "installed_version": AGENT,
                "release": signed_pin,
                "binary_sha256": DARWIN_BINARY_DIGEST,
            }
        }),
    )
    .await
    .unwrap();
    failed_next.status = db::Status::Failed;
    failed_next.error_code = Some("tool.agent_health_check_failed".into());
    failed_next.finished_at = Some(Utc::now());
    db::finish_operation(&failed_next).await.unwrap();
    let action = plan_macos_node_action(
        &app_state,
        &tool(CANARY_MAC_HOST).await,
        NEXT,
        DARWIN_NEXT_TARBALL_DIGEST,
        DARWIN_NEXT_BINARY_DIGEST,
        MigrationEligibility::Eligible,
    )
    .await
    .unwrap();
    assert_eq!(action, MacosNodeAction::Halted);
}

/// How a scripted Linux agent answers its next agent swap.
#[derive(Clone, Copy, Debug)]
enum Swap {
    /// The agent keeps running and records `tool.agent_update_busy` with this `busy_reason`.
    Busy(Option<&'static str>),
    /// The new agent runs and passed its checks.
    Install,
    /// The swap rolled back with this code.
    Fail(&'static str),
}

type Scripts = Arc<Mutex<std::collections::HashMap<String, std::collections::VecDeque<Swap>>>>;

/// A Hub whose fake Linux agents answer each agent swap from `scripts` (default: install) and
/// report it in their heartbeat, as `wait_for_swap` reads it. Every other Tool converges unchanged,
/// except an apt Tool named `held`, which fails.
fn scripted(app_state: &AppState, scripts: &Scripts) -> AppState {
    let presence = app_state.presence.clone();
    let scripts = Arc::clone(scripts);
    let agent = crate::bus::fake::Agent::new_with_node(move |node_name, kind, params| {
        if kind == action::NODE_CONVERGE && params["host_conn_server"] == true {
            return Ok(
                json!({"roles":{}, "host_conn_server_error":"conn.host_conn_server_restart_failed"}),
            );
        }
        if kind == action::NODE_CONVERGE && params["provider_cli"] == true {
            return Ok(json!({"roles":{}, "provider_cli_problem":"conn.provider_install_failed"}));
        }
        if kind != action::TOOL_CONVERGE {
            return Ok(json!({"roles": {}}));
        }
        let mut results = Vec::new();
        for tool in params["tools"].as_array().unwrap() {
            if !tools::is_core_tool(
                tool["manager"].as_str().unwrap_or_default(),
                tool["package"].as_str().unwrap_or_default(),
            ) {
                results.push(if tool["package"] == "held" {
                    json!({"id": tool["id"], "status": "failed",
                        "error_code": "tool.package_held", "error": "held"})
                } else {
                    json!({"id": tool["id"], "status": "installed", "outcome": "unchanged",
                        "installed_version": tool["desired_version"]})
                });
                continue;
            }
            let version = tool["desired_version"].as_str().unwrap().to_owned();
            let step = scripts
                .lock()
                .unwrap()
                .get_mut(node_name)
                .and_then(std::collections::VecDeque::pop_front)
                .unwrap_or(Swap::Install);
            let install_id = Uuid::new_v4();
            let mut hb = presence.online_agent(node_name).expect("node online");
            let (outcome, code, reason) = match step {
                Swap::Install => {
                    hb.runtime_version = Some(version.clone());
                    hb.sha256 = Some(DIGEST.into());
                    ("installed", None, None)
                }
                Swap::Busy(reason) => ("rolled_back", Some("tool.agent_update_busy"), reason),
                Swap::Fail(code) => ("rolled_back", Some(code), None),
            };
            hb.install = Some(
                serde_json::from_value(json!({
                    "id": install_id, "version": version, "previous": "old",
                    "outcome": outcome, "error": code.map(|c| format!("{c}: refused")),
                    "error_code": code, "busy_reason": reason, "at": Utc::now(),
                }))
                .unwrap(),
            );
            presence.test_put_agent(node_name, hb, Utc::now());
            results.push(json!({
                "id": tool["id"], "status": "swapping", "outcome": "applied",
                "install_id": install_id, "installed_version": "old",
                "source_sha256": tool["release"]["sha256"],
            }));
        }
        Ok(json!({"tools": results}))
    });
    let mut app_state = app_state.clone();
    app_state.bus = Arc::new(
        crate::bus::Bus::new(app_state.nats.clone(), &app_state.subject_prefix).with_agent(agent),
    );
    app_state
}

fn script(entries: &[(&str, &[Swap])]) -> Scripts {
    Arc::new(Mutex::new(
        entries
            .iter()
            .map(|(node, steps)| ((*node).to_owned(), steps.iter().copied().collect()))
            .collect(),
    ))
}

/// One agent-only automation pass for `agent_sha` on Hub [`HUB`].
async fn agent_tick(app_state: &AppState, agent_sha: &str) -> Work {
    tick(
        app_state,
        || Some(HUB.to_owned()),
        async |_, _| {
            Ok(Inspection {
                head: agent_sha.into(),
                green: None,
            })
        },
        async |_| Ok(Some(agent_sha.into())),
        async |sha, _| Ok(ResolvedPin::linux(pin(&sha, DIGEST))),
    )
    .await
    .unwrap()
}

/// Starts an admitted fleet converge, waits until it ends with `expected` and settles it.
async fn run_fleet(app_state: &AppState, work: Work, expected: db::Status) -> db::Operation {
    let Work::Fleet(admitted) = work else {
        panic!("expected a fleet converge, got {work:?}");
    };
    let id = admitted.operation.id;
    admitted.start(app_state);
    let operation = operations::wait_settled(app_state, id, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(operation.status, expected, "{operation:?}");
    assert!(matches!(
        settle(&state().await.unwrap()).await.unwrap(),
        Some(Work::Recheck)
    ));
    operation
}

async fn paused() -> bool {
    super::super::state().await.unwrap().pause.is_some()
}

fn latest_json(fleet: &State) -> Value {
    serde_json::to_value(fleet).unwrap()["latest"].clone()
}

async fn latest() -> Rollout {
    state().await.unwrap().latest.unwrap()
}

/// Moves the deferred retry's due time into the past, as the clock would.
async fn make_due() {
    let mut deferred = latest().await;
    assert_eq!(deferred.status, Status::Deferred);
    deferred.next_retry_at = Some(Utc::now() - TimeDelta::seconds(1));
    db::transaction(async |_| save(&deferred).await)
        .await
        .unwrap();
}

/// Pins `name`'s agent Tool to `sha` and reports it running there.
async fn runs_agent(app_state: &AppState, name: &str, sha: &str) {
    let core = tool(name).await;
    tools::set_intent(
        core.id,
        Some(sha),
        None,
        Some(&pin(sha, DIGEST)),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    tools::set_installed(core.id, Some(sha), Some(DIGEST), Utc::now())
        .await
        .unwrap();
    let mut heartbeat = app_state.presence.online_agent(name).unwrap();
    heartbeat.runtime_version = Some(sha.into());
    heartbeat.sha256 = Some(DIGEST.into());
    app_state
        .presence
        .test_put_agent(name, heartbeat, Utc::now());
}

/// An owned apt Tool named `held` on `node`, which the scripted agent fails.
async fn held_tool(node: &str) {
    tools::insert(
        &tools::NewTool {
            node,
            manager: "apt",
            package: "held",
            desired_version: Some("1.0"),
            version_constraint: None,
            apt_repository_id: None,
            release: None,
            status: "installed",
            installed_version: Some("0.9"),
            owned: true,
        },
        Utc::now(),
    )
    .await
    .unwrap();
}

fn agent_swaps(app_state: &AppState, node: &str) -> usize {
    app_state
        .bus
        .agent()
        .unwrap()
        .runs()
        .into_iter()
        .filter(|run| run.kind == action::TOOL_CONVERGE && run.node == node)
        .count()
}

async fn converges() -> usize {
    db::sql("SELECT COUNT(*) FROM operations WHERE kind = 'node.converge'")
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap_or(0) as usize
}

/// A canary `prod1`, `db`, whose agent change waits behind the canary, and `web`, which already
/// runs [`AGENT`]. The fleet already converged Hub [`HUB`], so an agent rollout is not full.
async fn fleet_of_three(app_state: &AppState) {
    three_outdated_agents(app_state).await;
    runs_agent(app_state, "web", AGENT).await;
}

async fn three_outdated_agents(app_state: &AppState) {
    record_serving().await;
    change(Change::Enable).await.unwrap();
    db::sql("UPDATE hub_fleet_rollout SET last_rolled_out_hub_sha = ?1 WHERE id = 1")
        .unwrap()
        .bind(HUB)
        .update()
        .await
        .unwrap();
    node(app_state, "prod1", &[], true).await;
    node(app_state, "web", &["app-prod"], true).await;
    node(app_state, "db", &["database"], true).await;
}

/// Runs the first attempt for [`AGENT`] and checks it deferred without pausing.
async fn defer_first(app_state: &AppState) -> db::Operation {
    let failed = run_fleet(
        app_state,
        agent_tick(app_state, AGENT).await,
        db::Status::Failed,
    )
    .await;
    assert!(!paused().await, "a retryable busy swap must not pause");
    assert_eq!(latest().await.status, Status::Deferred);
    failed
}

#[laravel::test(app = testing)]
async fn host_conn_server_rollout_agent_fleet_isolated_from_provider_and_restart_failures(
    app: Application,
) {
    use crate::hub_release::conn_server::{CONN_SERVER_FLOOR_COMMIT, tests as conn_server};

    let base = hub_state(&app).await;
    let mut app_state = scripted(&base, &script(&[]));
    app_state.serving_node = Some("web".into());
    three_outdated_agents(&app_state).await;
    conn_server::seed_s3_storage_config("https://s3.example.test").await;
    let _publication =
        conn_server::seed_conn_server_publication(CONN_SERVER_FLOOR_COMMIT, '8', 2048, Utc::now())
            .await;
    app_state.node_states.record(
        serde_json::from_value(json!({
            "node":"prod1", "observed_at":Utc::now(), "roles":{}, "tools":{}, "settings":"",
            "conn_server_observation":{"install":"missing","provider_cli_pending":true,
                "host":{"active":"older","healthy":true,"outcome":"ready"}}
        }))
        .unwrap(),
        Utc::now(),
    );

    let work = agent_tick(&app_state, AGENT).await;
    let fleet = run_fleet(&app_state, work, db::Status::Succeeded).await;
    assert_eq!(
        fleet.result.unwrap()["nodes"]["prod1"]["problems"],
        json!(["conn.provider_install_failed"])
    );
    let swaps: Vec<_> = app_state
        .bus
        .agent()
        .unwrap()
        .runs()
        .into_iter()
        .filter(|run| run.kind == action::TOOL_CONVERGE)
        .map(|run| run.node)
        .collect();
    assert_eq!(swaps, ["prod1", "db", "web"]);
    assert!(!paused().await);

    // The same node still owes Conn Server work. Only this operation fails.
    let conn_server = api::transaction(async || {
        converge::admit_node(&app_state, "prod1", Some(&[]), false).await
    })
    .await
    .unwrap();
    let id = conn_server.operation.id;
    conn_server.start(&app_state);
    let failed = operations::wait_settled(&app_state, id, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(failed.status, db::Status::Failed);
    assert_eq!(
        failed.error_code.as_deref(),
        Some("conn.host_conn_server_restart_failed")
    );
    assert!(!paused().await);
}

/// The 16 December pause: a replica transfer refused the canary's agent swap, and the Hub
/// paused automatic releases although the transfer ended seconds later. Now the rollout defers,
/// retries the same verified release after 30 s with no operator action, converges only the nodes
/// still waiting and advances the watermarks once.
#[laravel::test(app = testing)]
async fn busy_replica_transfer_defers_the_rollout_instead_of_pausing(app: Application) {
    let base = hub_state(&app).await;
    let scripts = script(&[(
        "prod1",
        &[Swap::Busy(Some("replica_transfer")), Swap::Install],
    )]);
    let app_state = scripted(&base, &scripts);
    fleet_of_three(&app_state).await;

    let failed = defer_first(&app_state).await;
    assert_eq!(failed.error_code.as_deref(), Some(BUSY_SWAP));
    let result = failed.result.clone().unwrap();
    assert_eq!(result["nodes"]["prod1"]["busy_reason"], REPLICA_TRANSFER);
    assert_eq!(result["nodes"]["db"]["held_by"]["node"], "prod1");
    assert!(
        matches!(
            result["nodes"]["web"]["status"].as_str(),
            Some("converged" | "unchanged")
        ),
        "{result}"
    );
    let shown = latest_json(&state().await.unwrap());
    assert_eq!(shown["status"], "deferred", "{shown}");
    assert_eq!(shown["error_code"], BUSY_SWAP);
    assert_eq!(shown["operation_id"], failed.id.to_string());
    assert_eq!(shown["retries"], json!({"prod1": 1}));
    let finished = failed.finished_at.unwrap();
    assert_eq!(
        shown["next_retry_at"],
        json!(finished + TimeDelta::seconds(30))
    );
    assert_eq!(
        shown["attempts"],
        json!([{
            "operation_id": failed.id, "finished_at": finished, "error_code": BUSY_SWAP,
            "nodes": {
                "db": {"error_code": CONVERGE_HELD, "busy_reason": null, "held_by": "prod1"},
                "prod1": {"error_code": BUSY_SWAP, "busy_reason": REPLICA_TRANSFER, "held_by": null},
            },
        }])
    );
    assert_eq!(state().await.unwrap().last_rolled_out_agent_sha, None);
    assert_eq!(
        agent_swaps(&app_state, "db"),
        0,
        "the held node got no swap"
    );

    // Before the cooldown ends, every trigger only waits.
    for _ in 0..2 {
        let Work::RetryFleet(deadline) = agent_tick(&app_state, AGENT).await else {
            panic!("a deferred retry waits for its due time");
        };
        assert!(deadline > Instant::now() + Duration::from_secs(25));
    }
    assert_eq!(converges().await, 1);

    // Duplicate delivery at the due time admits one Operation for the attempt.
    make_due().await;
    let retry = agent_tick(&app_state, AGENT).await;
    let Work::Fleet(admitted) = &retry else {
        panic!("a due retry admits a fleet converge, got {retry:?}");
    };
    assert_eq!(
        admitted.operation.input,
        json!({"nodes": ["prod1", "db"], "full": false, "agent_fleet":true}),
        "only the waiting nodes, canary first"
    );
    let key = format!("auto-release:{HUB}:{AGENT}:retry-1");
    let receipt = idb::find(RETRY_CALLER, RETRY_SCOPE, &key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receipt.operation_id, admitted.operation.id);
    assert_eq!(
        latest().await.retries,
        BTreeMap::from([("prod1".into(), 1)])
    );
    let retry_id = admitted.operation.id;
    let duplicate = settle(&state().await.unwrap()).await.unwrap();
    assert!(matches!(duplicate, Some(Work::WaitForFleet(id)) if id == retry_id));
    assert_eq!(converges().await, 2);

    run_fleet(&app_state, retry, db::Status::Succeeded).await;
    let fleet = state().await.unwrap();
    assert_eq!(fleet.last_rolled_out_agent_sha.as_deref(), Some(AGENT));
    assert_eq!(fleet.last_rolled_out_hub_sha.as_deref(), Some(HUB));
    let done = latest().await;
    assert_eq!(done.status, Status::Succeeded);
    assert!(done.retries.is_empty() && done.next_retry_at.is_none());
    assert_eq!(done.attempts.len(), 1, "the history stays");
    assert!(!paused().await);
    assert_eq!(agent_swaps(&app_state, "prod1"), 2);
    assert_eq!(agent_swaps(&app_state, "db"), 1);
    assert_eq!(
        agent_swaps(&app_state, "web"),
        0,
        "a successful node is never re-admitted"
    );

    // Watermarks advance once: the settled attempt is never settled again, and nothing reruns.
    assert!(settle(&state().await.unwrap()).await.unwrap().is_none());
    assert!(matches!(agent_tick(&app_state, AGENT).await, Work::Idle));
    assert_eq!(converges().await, 2);
}

#[laravel::test(app = testing)]
async fn active_orders_defer_only_the_busy_canary(app: Application) {
    let base = hub_state(&app).await;
    let busy = Swap::Busy(Some(ACTIVE_ORDERS));
    let app_state = scripted(&base, &script(&[("prod1", &[busy, busy, Swap::Install])]));
    three_outdated_agents(&app_state).await;

    let failed = defer_first(&app_state).await;
    assert_eq!(failed.input["nodes"], json!(["prod1", "db", "web"]));
    let nodes = &failed.result.unwrap()["nodes"];
    assert_eq!(nodes["prod1"]["status"], "failed");
    assert_eq!(nodes["prod1"]["error_code"], BUSY_SWAP);
    assert_eq!(nodes["prod1"]["busy_reason"], ACTIVE_ORDERS);
    for peer in ["db", "web"] {
        assert_eq!(nodes[peer]["status"], "converged");
        assert_eq!(agent_swaps(&app_state, peer), 1);
    }

    for status in [db::Status::Failed, db::Status::Succeeded] {
        let deferred = latest().await;
        assert_eq!(deferred.status, Status::Deferred);
        assert_eq!(deferred.pending(), ["prod1"]);
        assert_eq!(state().await.unwrap().last_rolled_out_agent_sha, None);
        make_due().await;
        let retry = run_fleet(&app_state, agent_tick(&app_state, AGENT).await, status).await;
        assert_eq!(retry.input["nodes"], json!(["prod1"]));
    }
    assert_eq!(agent_swaps(&app_state, "prod1"), 3);
    assert_eq!(latest().await.status, Status::Succeeded);
    assert_eq!(
        state().await.unwrap().last_rolled_out_agent_sha.as_deref(),
        Some(AGENT)
    );
    assert!(!paused().await);
}

/// A check survives the Hub that sent it. Only JetStream and the agent still know it is running.
#[laravel::test(app = testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_active_orders_retry_waits_for_the_taken_check(app: Application) {
    use futures::StreamExt as _;
    use orbit_proto::{stream, subject};

    let server = crate::nats_auth::tests::Live::boot().await;
    let mut base = (*hub_state(&app).await).clone();
    base.nats = server.hub.clone();
    let busy = Swap::Busy(Some(ACTIVE_ORDERS));
    let state = scripted(&base, &script(&[("prod1", &[busy, Swap::Install])]));
    three_outdated_agents(&state).await;
    let prefix = &state.subject_prefix;
    let wire = &*orbit_hub_core::testing::wire("prod1").await;
    state.bus.setup().await.unwrap();
    state.bus.ensure_node(wire).await.unwrap();
    let js = async_nats::jetstream::new(server.hub.clone());
    let consumer: async_nats::jetstream::consumer::PullConsumer = js
        .get_consumer_from_stream(stream::node_consumer(wire), stream::orders(prefix))
        .await
        .unwrap();
    let check = operations::first_order_id(Uuid::new_v4(), action::INSTANCE_CHECK);
    js.publish(subject::orders(prefix, wire), check.into())
        .await
        .unwrap()
        .await
        .unwrap();
    let mut deliveries = consumer.fetch().max_messages(1).messages().await.unwrap();
    let taken = deliveries.next().await.unwrap().unwrap();
    assert_eq!(state.bus.unfinished_orders(wire).await.unwrap(), (0, 1));

    defer_first(&state).await;
    assert_eq!(agent_swaps(&state, "db"), 1);
    assert_eq!(agent_swaps(&state, "web"), 1);
    make_due().await;
    for _ in 0..2 {
        let work = agent_tick(&state, AGENT).await;
        assert!(
            matches!(work, Work::RetryFleet(_)),
            "admitted a retry: {work:?}"
        );
        assert_eq!(converges().await, 1);
        assert_eq!(latest().await.retries["prod1"], 1);
    }
    // Neither a ready peer nor a stream of new checks may starve a retry.
    let mut deferred = latest().await;
    let first = &mut deferred.attempts[0];
    first
        .nodes
        .insert("db".into(), first.nodes["prod1"].clone());
    assert_eq!(active_order_wait(&state, &deferred).await, None);
    deferred.attempts[0].nodes.remove("db");
    deferred.attempts[0].finished_at -= orbit_proto::instance_check::CHECK_BUDGET;
    assert_eq!(active_order_wait(&state, &deferred).await, None);

    taken.double_ack().await.unwrap();
    let retry = run_fleet(
        &state,
        agent_tick(&state, AGENT).await,
        db::Status::Succeeded,
    )
    .await;
    assert_eq!(retry.input["nodes"], json!(["prod1"]));
    assert_eq!(agent_swaps(&state, "prod1"), 2);
}

#[laravel::test(app = testing)]
async fn a_failed_replacement_canary_holds_peers_with_its_own_code(app: Application) {
    let base = hub_state(&app).await;
    let code = "tool.agent_health_check_failed";
    let app_state = scripted(
        &base,
        &script(&[
            ("prod1", &[Swap::Busy(Some(ACTIVE_ORDERS))]),
            ("db", &[Swap::Fail(code)]),
        ]),
    );
    three_outdated_agents(&app_state).await;

    let failed = run_fleet(
        &app_state,
        agent_tick(&app_state, AGENT).await,
        db::Status::Failed,
    )
    .await;
    let nodes = &failed.result.unwrap()["nodes"];
    assert_eq!(nodes["prod1"]["busy_reason"], ACTIVE_ORDERS);
    assert_eq!(nodes["db"]["error_code"], code);
    assert_eq!(nodes["web"]["error_code"], CONVERGE_HELD);
    assert_eq!(nodes["web"]["held_by"]["node"], "db");
    assert_eq!(nodes["web"]["held_by"]["error_code"], code);
    assert_eq!(agent_swaps(&app_state, "web"), 0);
    assert_eq!(failed.error_code.as_deref(), Some(code));
    let rollout = latest().await;
    assert_eq!(rollout.error_code.as_deref(), Some(code));
    assert!(rollout.retries.is_empty());
}

/// A normal check can finish after ten minutes and still leave a full transfer budget.
#[laravel::test(app = testing)]
async fn a_ten_minute_check_does_not_pause_or_spend_transfer_retries(app: Application) {
    let base = hub_state(&app).await;
    let mut steps = vec![Swap::Busy(Some(ACTIVE_ORDERS)); 40];
    steps.extend([Swap::Busy(Some(REPLICA_TRANSFER)); 3]);
    let app_state = scripted(&base, &script(&[("prod1", &steps)]));
    fleet_of_three(&app_state).await;

    for delay in [15; 40].into_iter().chain([30, 60, 120]) {
        let failed = run_fleet(
            &app_state,
            agent_tick(&app_state, AGENT).await,
            db::Status::Failed,
        )
        .await;
        assert!(!paused().await);
        assert_eq!(
            latest().await.next_retry_at,
            Some(failed.finished_at.unwrap() + TimeDelta::seconds(delay))
        );
        make_due().await;
    }
    run_fleet(
        &app_state,
        agent_tick(&app_state, AGENT).await,
        db::Status::Succeeded,
    )
    .await;
    assert!(!paused().await);
    assert!(latest().await.retries.is_empty());
}

/// A stuck order gets the full check timeout plus ten minutes, then pauses with the original busy code.
#[laravel::test(app = testing)]
async fn active_orders_exhaustion_pauses_and_resume_keeps_the_budget(app: Application) {
    const RETRIES: usize = orbit_proto::instance_check::CHECK_BUDGET
        .as_secs()
        .div_ceil(15) as usize
        + 40;
    let base = hub_state(&app).await;
    let busy = Swap::Busy(Some(ACTIVE_ORDERS));
    let scripts = script(&[("prod1", &[busy; RETRIES + 1])]);
    let app_state = scripted(&base, &scripts);
    fleet_of_three(&app_state).await;

    let mut work = agent_tick(&app_state, AGENT).await;
    for used in 1..=RETRIES {
        let failed = run_fleet(&app_state, work, db::Status::Failed).await;
        assert!(!paused().await);
        let deferred = latest().await;
        assert_eq!(deferred.status, Status::Deferred);
        assert_eq!(deferred.retries["prod1"], used);
        assert_eq!(
            deferred.next_retry_at,
            Some(failed.finished_at.unwrap() + TimeDelta::seconds(15))
        );
        make_due().await;
        work = agent_tick(&app_state, AGENT).await;
    }
    run_fleet(&app_state, work, db::Status::Failed).await;
    let fleet = super::super::state().await.unwrap();
    let pause = fleet.pause.unwrap();
    assert_eq!(pause.reason, super::super::PauseReason::FleetRolloutFailed);
    assert_eq!(pause.error_code.as_deref(), Some(BUSY_SWAP));
    let exhausted = latest().await;
    assert_eq!(exhausted.status, Status::Failed);
    assert_eq!(exhausted.error_code.as_deref(), Some(BUSY_SWAP));
    assert_eq!(exhausted.attempts.len(), RETRIES + 1);
    assert_eq!(exhausted.retries["prod1"], RETRIES);
    assert!(exhausted.next_retry_at.is_none());
    assert_eq!(fleet.fleet.last_rolled_out_agent_sha, None);
    assert_eq!(agent_swaps(&app_state, "prod1"), RETRIES + 1);

    // Resume rechecks without a new budget: the next busy refusal pauses at once.
    scripts
        .lock()
        .unwrap()
        .insert("prod1".into(), [busy].into());
    change(Change::Resume).await.unwrap();
    run_fleet(
        &app_state,
        agent_tick(&app_state, AGENT).await,
        db::Status::Failed,
    )
    .await;
    assert!(paused().await);
    assert_eq!(latest().await.attempts.len(), RETRIES + 2);
}

/// The retry lives in the stored rollout: a Hub that starts again waits for the stored due
/// time, then retries once.
#[laravel::test(app = testing)]
async fn a_restart_between_attempts_resumes_from_the_stored_retry_time(app: Application) {
    let base = hub_state(&app).await;
    let scripts = script(&[("prod1", &[Swap::Busy(Some("replica_transfer"))])]);
    let app_state = scripted(&base, &scripts);
    fleet_of_three(&app_state).await;
    let failed = defer_first(&app_state).await;

    // A new process: a fresh bus and no wait state, the same database and agents.
    let mut restarted = app_state.clone();
    restarted.bus = Arc::new(
        crate::bus::Bus::new(base.nats.clone(), &base.subject_prefix)
            .with_agent(Arc::clone(app_state.bus.agent().unwrap())),
    );
    let due = failed.finished_at.unwrap() + TimeDelta::seconds(30);
    let Work::RetryFleet(deadline) = agent_tick(&restarted, AGENT).await else {
        panic!("the stored retry waits after a restart");
    };
    let remaining = deadline - Instant::now();
    assert!(remaining <= (due - Utc::now()).to_std().unwrap() + Duration::from_secs(1));
    make_due().await;
    run_fleet(
        &restarted,
        agent_tick(&restarted, AGENT).await,
        db::Status::Succeeded,
    )
    .await;
    assert_eq!(converges().await, 2);
    assert_eq!(
        state().await.unwrap().last_rolled_out_agent_sha.as_deref(),
        Some(AGENT)
    );
}

/// A rollout record stored before busy-swap retries existed still reads, and acts as before.
#[laravel::test(app = testing)]
async fn a_rollout_stored_before_retries_still_reads(_app: Application) {
    let stored = json!({
        "status": "failed", "operation_id": null, "hub_sha": HUB, "agent_sha": AGENT,
        "nodes": ["prod1"], "started_at": Utc::now(), "finished_at": Utc::now(),
        "error_code": "tool.agent_health_check_failed", "message": "failed",
    });
    db::sql("UPDATE hub_fleet_rollout SET latest = ?1 WHERE id = 1")
        .unwrap()
        .bind(stored.to_string())
        .update()
        .await
        .unwrap();
    let old = latest().await;
    assert_eq!(old.status, Status::Failed);
    assert!(old.attempts.is_empty() && old.retries.is_empty() && old.next_retry_at.is_none());
    let shown = latest_json(&state().await.unwrap());
    assert!(shown.get("attempts").is_none() && shown.get("next_retry_at").is_none());
}

/// A busy agent Tool next to another failed Tool on the same node is not a busy-only failure:
/// it never consumes busy-swap retries and pauses after the 3-attempt transient budget exhausts.
#[laravel::test(app = testing)]
async fn a_busy_swap_with_another_tool_failure_on_the_node_pauses(app: Application) {
    let base = hub_state(&app).await;
    let busy = Swap::Busy(Some("replica_transfer"));
    let scripts = script(&[("prod1", &[busy, busy, busy])]);
    let app_state = scripted(&base, &scripts);
    fleet_of_three(&app_state).await;
    held_tool("prod1").await;

    for (attempt, delay) in [(1, Some(60)), (2, Some(300)), (3, None)] {
        let failed = run_fleet(
            &app_state,
            agent_tick(&app_state, AGENT).await,
            db::Status::Failed,
        )
        .await;
        // The agent Tool's code leads, but the node reports no busy cause and both Tools.
        assert_eq!(failed.error_code.as_deref(), Some(BUSY_SWAP));
        let prod1 = &failed.result.as_ref().unwrap()["nodes"]["prod1"];
        assert!(prod1.get("busy_reason").is_none(), "{prod1}");
        let codes: Vec<_> = prod1["tools"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["error_code"].clone())
            .collect();
        assert!(codes.contains(&json!(BUSY_SWAP)) && codes.contains(&json!("tool.package_held")));
        let current = latest().await;
        assert!(current.retries.is_empty(), "attempt {attempt}");
        if let Some(delay) = delay {
            assert!(!paused().await, "attempt {attempt} defers before pausing");
            assert_eq!(current.status, Status::Deferred);
            assert_eq!(
                current.next_retry_at,
                Some(failed.finished_at.unwrap() + TimeDelta::seconds(delay))
            );
            make_due().await;
        } else {
            assert!(paused().await);
            assert_eq!(current.status, Status::Failed);
        }
    }
}

/// Any other node failing in the same Operation uses the transient-failure retry budget (never the
/// busy-swap budget) and pauses after 3 consecutive failures with the genuine failure's code,
/// never the busy canary's.
#[laravel::test(app = testing)]
async fn a_concurrent_hard_failure_pauses(app: Application) {
    let base = hub_state(&app).await;
    let busy = Swap::Busy(Some("replica_transfer"));
    let scripts = script(&[("prod1", &[busy, busy, busy])]);
    let app_state = scripted(&base, &scripts);
    fleet_of_three(&app_state).await;
    held_tool("web").await;

    for delay in [Some(60), Some(300), None] {
        let failed = run_fleet(
            &app_state,
            agent_tick(&app_state, AGENT).await,
            db::Status::Failed,
        )
        .await;
        let nodes = &failed.result.as_ref().unwrap()["nodes"];
        assert_eq!(nodes["prod1"]["busy_reason"], REPLICA_TRANSFER);
        assert_eq!(nodes["web"]["error_code"], "tool.converge_failed");
        // The busy canary comes first in node order, so the Operation's own code is the busy one.
        assert_eq!(failed.error_code.as_deref(), Some(BUSY_SWAP));
        if let Some(delay) = delay {
            assert!(!paused().await);
            let deferred = latest().await;
            assert_eq!(deferred.status, Status::Deferred);
            assert_eq!(deferred.error_code.as_deref(), Some("tool.converge_failed"));
            assert!(deferred.retries.is_empty());
            assert_eq!(
                deferred.next_retry_at,
                Some(failed.finished_at.unwrap() + TimeDelta::seconds(delay))
            );
            make_due().await;
        }
    }
    // The pause carries the genuine failure's code, never the busy canary's.
    let pause = super::super::state().await.unwrap().pause.unwrap();
    assert_eq!(pause.reason, super::super::PauseReason::FleetRolloutFailed);
    assert_eq!(pause.error_code.as_deref(), Some("tool.converge_failed"));
    let failed_rollout = latest().await;
    assert_eq!(failed_rollout.status, Status::Failed);
    assert_eq!(
        failed_rollout.error_code.as_deref(),
        Some("tool.converge_failed")
    );
    assert!(
        failed_rollout
            .message
            .as_deref()
            .is_some_and(|message| message.contains("web: ")),
        "the pause names the failed node: {:?}",
        failed_rollout.message
    );
    assert!(failed_rollout.retries.is_empty());
    assert_eq!(failed_rollout.attempts.len(), 3);
    assert!(failed_rollout.next_retry_at.is_none());
}

/// Refusals without a retryable cause and genuine swap failures never consume the busy-swap
/// budget: they defer twice (`60s` -> `5m`) and pause on the 3rd consecutive failure.
#[laravel::test(app = testing)]
async fn genuine_swap_failures_pause(app: Application) {
    let base = hub_state(&app).await;
    let scripts = script(&[(
        "prod1",
        &[
            Swap::Busy(None),
            Swap::Busy(Some("swap_pending")),
            Swap::Fail("tool.agent_health_check_failed"),
        ],
    )]);
    let app_state = scripted(&base, &scripts);
    fleet_of_three(&app_state).await;
    for (code, delay) in [
        (BUSY_SWAP, Some(60)),
        (BUSY_SWAP, Some(300)),
        ("tool.agent_health_check_failed", None),
    ] {
        let op = run_fleet(
            &app_state,
            agent_tick(&app_state, AGENT).await,
            db::Status::Failed,
        )
        .await;
        let current = latest().await;
        assert_eq!(current.error_code.as_deref(), Some(code));
        assert!(current.retries.is_empty(), "{code}");
        if let Some(delay) = delay {
            assert!(!paused().await, "{code}");
            assert_eq!(current.status, Status::Deferred);
            assert_eq!(
                current.next_retry_at,
                Some(op.finished_at.unwrap() + TimeDelta::seconds(delay))
            );
            make_due().await;
        } else {
            assert!(paused().await, "{code}");
            assert_eq!(current.status, Status::Failed);
            assert_eq!(current.attempts.len(), 3);
            assert!(current.next_retry_at.is_none());
        }
    }
}

/// Disabling, an operator pause and a held target keep a deferred retry from running without
/// spending or resetting its budget. Enabling or resuming retries it.
#[laravel::test(app = testing)]
async fn disable_pause_and_resume_during_the_cooldown_keep_the_budget(app: Application) {
    let base = hub_state(&app).await;
    let scripts = script(&[(
        "prod1",
        &[Swap::Busy(Some("replica_transfer")), Swap::Install],
    )]);
    let app_state = scripted(&base, &scripts);
    fleet_of_three(&app_state).await;
    defer_first(&app_state).await;
    make_due().await;

    change(Change::Disable).await.unwrap();
    assert!(matches!(agent_tick(&app_state, AGENT).await, Work::Idle));
    change(Change::Enable).await.unwrap();
    db::transaction(async |_| super::super::pause_fleet(HUB, Some("operator")).await)
        .await
        .unwrap();
    assert!(matches!(agent_tick(&app_state, AGENT).await, Work::Idle));
    assert_eq!(converges().await, 1);
    change(Change::Resume).await.unwrap();

    // A target another Operation holds waits without spending the attempt.
    let claim = app_state
        .locks
        .try_claim([orbit_hub_core::testing::node_lock("db").await])
        .unwrap();
    assert!(
        matches!(agent_tick(&app_state, AGENT).await, Work::Busy(nodes) if nodes == ["prod1", "db"])
    );
    let deferred = latest().await;
    assert_eq!(deferred.status, Status::Deferred);
    assert_eq!(deferred.retries["prod1"], 1);
    drop(claim);

    let retry = agent_tick(&app_state, AGENT).await;
    assert_eq!(
        latest().await.retries["prod1"],
        1,
        "no reset, no extra spend"
    );
    run_fleet(&app_state, retry, db::Status::Succeeded).await;
    assert_eq!(converges().await, 2);
    assert_eq!(
        state().await.unwrap().last_rolled_out_agent_sha.as_deref(),
        Some(AGENT)
    );
}

/// A newer verified release, another Hub commit or a changed pin invalidates the deferred
/// retry: automation starts a fresh attempt instead of the stale one.
#[laravel::test(app = testing)]
async fn a_superseding_release_or_changed_pin_invalidates_the_deferred_retry(app: Application) {
    let base = hub_state(&app).await;
    let busy = Swap::Busy(Some("replica_transfer"));
    let scripts = script(&[("prod1", &[busy, busy, busy])]);
    let app_state = scripted(&base, &scripts);
    fleet_of_three(&app_state).await;
    defer_first(&app_state).await;

    // A newer Agent commit, still inside the cooldown: its own attempt, its own budget.
    let newer = agent_tick(&app_state, NEXT).await;
    let Work::Fleet(admitted) = &newer else {
        panic!("a newer release starts at once, got {newer:?}");
    };
    assert_eq!(
        admitted.operation.input["nodes"],
        json!(["prod1", "db", "web"])
    );
    let fresh = latest().await;
    assert_eq!(fresh.agent_sha.as_deref(), Some(NEXT));
    assert!(fresh.retries.is_empty() && fresh.attempts.is_empty());
    assert_eq!(tool("prod1").await.desired_version.as_deref(), Some(NEXT));
    run_fleet(&app_state, newer, db::Status::Failed).await;
    assert_eq!(latest().await.retries["prod1"], 1);

    // A changed pin on a waiting node: the stale retry is not admitted for its old nodes.
    let core = tool("db").await;
    tools::set_intent(
        core.id,
        Some(AGENT),
        None,
        Some(&pin(AGENT, DIGEST)),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    make_due().await;
    let repinned = agent_tick(&app_state, NEXT).await;
    let Work::Fleet(admitted) = &repinned else {
        panic!("a changed pin starts a fresh attempt, got {repinned:?}");
    };
    assert_eq!(
        admitted.operation.input["nodes"],
        json!(["prod1", "db", "web"])
    );
    assert_eq!(tool("db").await.desired_version.as_deref(), Some(NEXT));
    assert_eq!(
        latest().await.retries["prod1"],
        1,
        "the same release keeps its budget"
    );
    run_fleet(&app_state, repinned, db::Status::Failed).await;
    assert_eq!(latest().await.retries["prod1"], 2);

    // Another deployed Hub commit: a fresh attempt for it.
    let stale_sha = tick(
        &app_state,
        || Some(ORIGINAL.to_owned()),
        async |_, _| {
            Ok(Inspection {
                head: NEXT.into(),
                green: None,
            })
        },
        async |_| Ok(Some(NEXT.into())),
        async |sha, _| Ok(ResolvedPin::linux(pin(&sha, DIGEST))),
    )
    .await
    .unwrap();
    let Work::Fleet(admitted) = &stale_sha else {
        panic!("another Hub commit starts a fresh attempt, got {stale_sha:?}");
    };
    assert_eq!(admitted.operation.input["full"], false);
    let fresh = latest().await;
    assert_eq!(fresh.hub_sha, ORIGINAL);
    assert!(fresh.retries.is_empty());
}

/// A canary that finished its transfer and already runs the target needs no swap on the retry;
/// a busy dependent then retries on its own budget while successful nodes stay done.
#[laravel::test(app = testing)]
async fn a_node_already_on_the_target_is_satisfied_and_partial_success_holds(app: Application) {
    let base = hub_state(&app).await;
    let busy = Swap::Busy(Some("replica_transfer"));
    let scripts = script(&[
        ("prod1", &[busy]),
        ("db", &[Swap::Busy(Some(ACTIVE_ORDERS)), Swap::Install]),
    ]);
    let app_state = scripted(&base, &scripts);
    fleet_of_three(&app_state).await;
    defer_first(&app_state).await;

    runs_agent(&app_state, "prod1", AGENT).await;
    make_due().await;
    let failed = run_fleet(
        &app_state,
        agent_tick(&app_state, AGENT).await,
        db::Status::Failed,
    )
    .await;
    assert_eq!(failed.input["nodes"], json!(["prod1", "db"]));
    assert_eq!(agent_swaps(&app_state, "prod1"), 1, "no second swap");
    let nodes = &failed.result.as_ref().unwrap()["nodes"];
    assert_ne!(nodes["prod1"]["status"], "failed", "{nodes}");
    assert_eq!(nodes["db"]["busy_reason"], ACTIVE_ORDERS);
    let deferred = latest().await;
    assert_eq!(deferred.status, Status::Deferred);
    assert_eq!(
        deferred.retries,
        BTreeMap::from([("db".into(), 1), ("prod1".into(), 1)])
    );
    assert_eq!(
        deferred.next_retry_at,
        Some(failed.finished_at.unwrap() + TimeDelta::seconds(15))
    );
    assert_eq!(deferred.pending(), ["db"]);

    make_due().await;
    let last = agent_tick(&app_state, AGENT).await;
    let Work::Fleet(admitted) = &last else {
        panic!("expected the dependent's retry, got {last:?}");
    };
    assert_eq!(admitted.operation.input["nodes"], json!(["db"]));
    run_fleet(&app_state, last, db::Status::Succeeded).await;
    assert_eq!(agent_swaps(&app_state, "prod1"), 1);
    assert_eq!(agent_swaps(&app_state, "web"), 0);
    assert_eq!(
        state().await.unwrap().last_rolled_out_agent_sha.as_deref(),
        Some(AGENT)
    );
}

fn operation(status: db::Status, nodes: Value) -> db::Operation {
    let names: Vec<_> = nodes
        .as_object()
        .map(|nodes| nodes.keys().cloned().collect())
        .unwrap_or_default();
    db::Operation {
        id: Uuid::new_v4(),
        node: "*".into(),
        kind: "node.converge".into(),
        input: json!({"nodes": names, "full": false}),
        status,
        result: Some(json!({"nodes": nodes})),
        error: Some("prod1: refused".into()),
        error_code: Some(BUSY_SWAP.into()),
        created_at: Utc::now(),
        finished_at: Some(Utc::now()),
    }
}

fn busy_node() -> Value {
    json!({"status": "failed", "error_code": BUSY_SWAP, "busy_reason": REPLICA_TRANSFER})
}

fn held(held_by: Value) -> Value {
    json!({"status": "held", "error_code": CONVERGE_HELD, "held_by": held_by})
}

fn verdict(operation: &db::Operation) -> Verdict {
    classify(operation).verdict
}

/// Only structured outcomes allow a retry: a hold must name a busy node of the same Operation and
/// its busy cause; anything missing, unknown or different fails.
#[test]
fn a_hold_without_causal_evidence_or_any_unknown_outcome_fails() {
    let cause = json!({"node": "prod1", "error_code": BUSY_SWAP, "busy_reason": REPLICA_TRANSFER});
    let retry = |nodes: Value| verdict(&operation(db::Status::Failed, nodes));
    assert_eq!(
        retry(
            json!({"prod1": busy_node(), "db": held(cause.clone()), "web": {"status": "unchanged"}})
        ),
        Verdict::Retry {
            busy: vec!["prod1".into()]
        }
    );
    for (case, nodes) in [
        (
            "hold without held_by",
            json!({"prod1": busy_node(), "db": held(Value::Null)}),
        ),
        (
            "hold naming a node that did not fail busy",
            json!({"prod1": busy_node(), "web": {"status": "converged"},
                "db": held(json!({"node": "web", "error_code": BUSY_SWAP, "busy_reason": REPLICA_TRANSFER}))}),
        ),
        (
            "hold naming a node outside the Operation",
            json!({"prod1": busy_node(),
                "db": held(json!({"node": "other", "error_code": BUSY_SWAP, "busy_reason": REPLICA_TRANSFER}))}),
        ),
        (
            "hold naming a different retryable cause",
            json!({"prod1": busy_node(),
                "db": held(json!({"node": "prod1", "error_code": BUSY_SWAP, "busy_reason": ACTIVE_ORDERS}))}),
        ),
        (
            "hold without the busy reason",
            json!({"prod1": busy_node(),
                "db": held(json!({"node": "prod1", "error_code": BUSY_SWAP}))}),
        ),
        (
            "hold for another cause",
            json!({"prod1": busy_node(),
                "db": held(json!({"node": "prod1", "error_code": "tool.agent_health_check_failed"}))}),
        ),
        (
            "generic hold code without held",
            json!({"prod1": busy_node(), "db": {"status": "failed", "error_code": CONVERGE_HELD}}),
        ),
        (
            "only held, nothing busy",
            json!({"db": held(cause.clone())}),
        ),
        (
            "busy with another reason",
            json!({"prod1": {"status": "failed", "error_code": BUSY_SWAP, "busy_reason": "swap_pending"}}),
        ),
        (
            "busy without a reason",
            json!({"prod1": {"status": "failed", "error_code": BUSY_SWAP}}),
        ),
        (
            "busy next to another failure",
            json!({"prod1": busy_node(), "web": {"status": "failed", "error_code": "role.prerequisite_conflict"}}),
        ),
        (
            "unknown status",
            json!({"prod1": busy_node(), "web": {"status": "skipped"}}),
        ),
    ] {
        assert_eq!(retry(nodes), Verdict::Fail, "{case}");
    }

    let mut missing = operation(db::Status::Failed, json!({"prod1": busy_node()}));
    missing.input["nodes"] = json!(["prod1", "db"]);
    assert_eq!(
        verdict(&missing),
        Verdict::Fail,
        "a node without an outcome"
    );
    let mut unread = operation(db::Status::Failed, json!({"prod1": busy_node()}));
    unread.result = None;
    assert_eq!(verdict(&unread), Verdict::Fail, "no result");
    assert_eq!(
        verdict(&operation(
            db::Status::Cancelled,
            json!({"prod1": busy_node()})
        )),
        Verdict::Fail,
        "cancelled"
    );
}

/// The retry clock at its boundaries: a retry is due exactly at its time, each busy node takes its
/// own next delay, the longest delay wins, and a used-up node takes nothing.
#[test]
fn retry_times_hold_at_their_boundaries() {
    let failed = Utc::now();
    let due = failed + TimeDelta::seconds(30);
    assert_eq!(
        until_due(due, due - TimeDelta::milliseconds(1)),
        Some(Duration::from_millis(1))
    );
    assert_eq!(until_due(due, due), None);
    assert_eq!(until_due(due, due + TimeDelta::seconds(1)), None);

    let mut rollout = Rollout::new(HUB, Some(AGENT), vec!["prod1".into(), "db".into()]);
    let mut transfer = operation(db::Status::Failed, json!({"prod1": busy_node()}));
    transfer.finished_at = Some(failed);
    for delay in [30, 60] {
        settle_failure(&mut rollout, &transfer);
        assert_eq!(
            rollout.next_retry_at,
            Some(failed + TimeDelta::seconds(delay))
        );
    }

    let mut both = operation(
        db::Status::Failed,
        json!({
            "prod1": busy_node(),
            "db": {"status": "failed", "error_code": BUSY_SWAP, "busy_reason": ACTIVE_ORDERS},
        }),
    );
    both.finished_at = Some(failed);
    settle_failure(&mut rollout, &both);
    assert_eq!(
        rollout.next_retry_at,
        Some(failed + TimeDelta::seconds(120))
    );
    assert_eq!(
        rollout.retries,
        BTreeMap::from([("db".into(), 1), ("prod1".into(), 3)])
    );
    settle_failure(&mut rollout, &both);
    assert_eq!(rollout.status, Status::Failed);
    assert!(rollout.next_retry_at.is_none());
    assert_eq!(rollout.retries["prod1"], 3, "exhaustion takes no retry");
    assert_eq!(
        rollout.retries["db"], 1,
        "a used-up node blocks every retry"
    );
}

/// A held dependent never retries without the busy canary it waits for: a canary that left the
/// fleet during the cooldown invalidates the retry, and a fresh attempt selects the nodes anew.
#[laravel::test(app = testing)]
async fn a_held_node_never_retries_without_its_busy_canary(app: Application) {
    let base = hub_state(&app).await;
    let scripts = script(&[("prod1", &[Swap::Busy(Some("replica_transfer"))])]);
    let app_state = scripted(&base, &scripts);
    fleet_of_three(&app_state).await;
    defer_first(&app_state).await;

    let heartbeat = app_state.presence.online_agent("prod1").unwrap();
    app_state
        .presence
        .test_put_agent("prod1", heartbeat, Utc::now() - TimeDelta::days(1));
    assert!(!app_state.presence.is_online("prod1"));
    make_due().await;
    let work = agent_tick(&app_state, AGENT).await;
    let Work::Fleet(admitted) = &work else {
        panic!("expected a fresh attempt, got {work:?}");
    };
    assert_eq!(admitted.operation.input["nodes"], json!(["db", "web"]));
    assert_eq!(
        latest().await.retries["prod1"],
        1,
        "the fresh attempt keeps the release's budget"
    );
    assert!(
        idb::find(
            RETRY_CALLER,
            RETRY_SCOPE,
            &format!("auto-release:{HUB}:{AGENT}:retry-1")
        )
        .await
        .unwrap()
        .is_none(),
        "no retry was admitted"
    );
}

/// When an `app-dev` node (e.g. `beast`) is actively streaming as the source of an open
/// `instance.replica` transfer, `Batch::select` promotes an idle same-tier peer (`sabre`) ahead of
/// it as the Linux canary (while still keeping `app-dev` ahead of `app-prod`). As a result, all
/// non-busy Linux nodes converge concurrently on Attempt 1 instead of being held behind `beast`.
#[laravel::test(app = testing)]
async fn active_replica_source_is_deprioritized_behind_idle_same_tier_canary(app: Application) {
    let base = hub_state(&app).await;
    let scripts = script(&[(
        "beast",
        &[Swap::Busy(Some("replica_transfer")), Swap::Install],
    )]);
    let app_state = scripted(&base, &scripts);

    record_serving().await;
    change(Change::Enable).await.unwrap();
    db::sql("UPDATE hub_fleet_rollout SET last_rolled_out_hub_sha = ?1 WHERE id = 1")
        .unwrap()
        .bind(HUB)
        .update()
        .await
        .unwrap();
    node(&app_state, "beast", &["app-dev"], true).await;
    node(&app_state, "sabre", &["app-dev"], true).await;
    node(&app_state, "prod1", &["app-prod"], true).await;

    // Without an active replica transfer, alphabetical order puts `beast` first.
    let idle_batch = Batch::select(&app_state, Some(AGENT)).await.unwrap();
    assert_eq!(idle_batch.nodes, vec!["beast", "sabre", "prod1"]);

    // With an open outgoing `instance.replica` transfer from `beast` -> `sabre`, `sabre` moves
    // ahead of `beast` in the `app-dev` risk tier, while `prod1` stays last.
    let replica_op = operations::record(
        "sabre",
        orbit_proto::action::INSTANCE_REPLICA,
        json!({
            "source_instance_id": 106,
            "source": "beast",
            "destination": "sabre",
            "enabled": true,
            "intended_version": AGENT,
        }),
    )
    .await
    .unwrap();
    let busy_batch = Batch::select(&app_state, Some(AGENT)).await.unwrap();
    assert_eq!(busy_batch.nodes, vec!["sabre", "beast", "prod1"]);

    // Attempt 1 admits into Hub FIFO (`status: "queued"`) while `replica_op` holds Shared on
    // `beast` (source) and `sabre` (destination): no agent rollout pins are written and no orders
    // run until `replica_op` settles.
    let work = agent_tick(&app_state, AGENT).await;
    let Work::Fleet(admitted) = work else {
        panic!("expected a queued fleet converge, got {work:?}");
    };
    assert_eq!(admitted.operation.status, db::Status::Queued);
    assert_eq!(
        admitted.operation.input["nodes"],
        json!(["sabre", "beast", "prod1"])
    );
    for name in ["sabre", "beast", "prod1"] {
        let t = tool(name).await;
        assert_ne!(
            t.desired_version.as_deref(),
            Some(AGENT),
            "fleet rollout pin on {name} must stay deferred while queued behind active replica"
        );
        assert!(
            t.release.is_none(),
            "fleet release pin on {name} must stay deferred while queued behind active replica"
        );
    }
    let op_id = admitted.operation.id;
    admitted.start(&app_state);
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        db::get_operation(op_id).await.unwrap().unwrap().status,
        db::Status::Queued,
        "fleet converge must stay queued while replica_op is open"
    );

    // Finish the replica transfer: the queued fleet converge automatically acquires exclusive
    // ownership, applies its deferred pins, converges `sabre` (canary) AND `prod1` concurrently,
    // and preserves agent-side `Swap::Busy` handling on `beast` (`beast` deferred alone).
    let mut done_replica = replica_op;
    done_replica.status = db::Status::Succeeded;
    done_replica.finished_at = Some(Utc::now());
    db::finish_operation(&done_replica).await.unwrap();

    let failed = operations::wait_settled(&app_state, op_id, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(failed.status, db::Status::Failed, "{failed:?}");
    assert!(matches!(
        settle(&state().await.unwrap()).await.unwrap(),
        Some(Work::Recheck)
    ));
    let result = failed.result.clone().unwrap();
    assert_eq!(result["nodes"]["sabre"]["status"], "converged", "{result}");
    assert_eq!(result["nodes"]["prod1"]["status"], "converged", "{result}");
    assert_eq!(result["nodes"]["beast"]["status"], "failed", "{result}");
    assert_eq!(result["nodes"]["beast"]["error_code"], BUSY_SWAP);
    assert_eq!(result["nodes"]["beast"]["busy_reason"], REPLICA_TRANSFER);
    assert_eq!(latest().await.pending(), vec!["beast".to_owned()]);

    // Attempt 2 retries and converges only `beast`.
    make_due().await;
    let retry = agent_tick(&app_state, AGENT).await;
    let Work::Fleet(admitted) = &retry else {
        panic!("expected retry converge for beast, got {retry:?}");
    };
    assert_eq!(admitted.operation.input["nodes"], json!(["beast"]));
    run_fleet(&app_state, retry, db::Status::Succeeded).await;
    assert_eq!(
        state().await.unwrap().last_rolled_out_agent_sha.as_deref(),
        Some(AGENT)
    );
}

/// A transient fleet rollout failure retries twice (`60s` -> `5m`) before pausing on the 3rd
/// consecutive failure for the same commit, and recovers cleanly without pausing if a retry
/// succeeds.
#[laravel::test(app = testing)]
async fn transient_fleet_rollout_retries_with_backoff_and_recovers_or_pauses_on_third(
    app: Application,
) {
    let base = hub_state(&app).await;
    let scripts = script(&[(
        "prod1",
        &[Swap::Fail("role.converge_failed"), Swap::Install],
    )]);
    let app_state = scripted(&base, &scripts);
    fleet_of_three(&app_state).await;

    // Attempt 1 fails -> schedules 60s backoff retry without pausing.
    let failed = run_fleet(
        &app_state,
        agent_tick(&app_state, AGENT).await,
        db::Status::Failed,
    )
    .await;
    assert!(!paused().await);
    let deferred = latest().await;
    assert_eq!(deferred.status, Status::Deferred);
    assert_eq!(deferred.error_code.as_deref(), Some("role.converge_failed"));
    assert_eq!(
        deferred.next_retry_at,
        Some(failed.finished_at.unwrap() + TimeDelta::seconds(60))
    );
    assert!(matches!(
        agent_tick(&app_state, AGENT).await,
        Work::RetryFleet(_)
    ));

    // Once due, Attempt 2 succeeds -> automation never paused and watermark advances.
    make_due().await;
    run_fleet(
        &app_state,
        agent_tick(&app_state, AGENT).await,
        db::Status::Succeeded,
    )
    .await;
    assert!(!paused().await);
    assert_eq!(
        state().await.unwrap().last_rolled_out_agent_sha.as_deref(),
        Some(AGENT)
    );
}

/// When `auto-release` is paused specifically with `fleet_rollout_failed`, a strictly newer
/// verified green commit on `main` (either a Hub hotfix or an Agent-only hotfix) automatically
/// clears the pause and rolls the newer commit with a fresh retry budget.
#[laravel::test(app = testing)]
async fn newer_verified_green_commit_auto_heals_fleet_rollout_failed_pause(app: Application) {
    let base = hub_state(&app).await;
    let fail = Swap::Fail("role.converge_failed");
    let scripts = script(&[("prod1", &[fail, fail, fail, Swap::Install])]);
    let app_state = scripted(&base, &scripts);
    fleet_of_three(&app_state).await;

    // 3 consecutive failures on AGENT pause auto-release with `fleet_rollout_failed`.
    for i in 0..3 {
        run_fleet(
            &app_state,
            agent_tick(&app_state, AGENT).await,
            db::Status::Failed,
        )
        .await;
        if i < 2 {
            assert!(!paused().await);
            make_due().await;
        }
    }
    let pause = super::super::state().await.unwrap().pause.unwrap();
    assert_eq!(pause.reason, super::super::PauseReason::FleetRolloutFailed);

    // Same commit stays paused.
    assert!(matches!(agent_tick(&app_state, AGENT).await, Work::Idle));
    assert!(paused().await);

    // Case 1: Strictly newer verified green Agent-only commit `NEXT` clears `fleet_rollout_failed`
    // pause and admits the rollout with a fresh retry budget.
    let work = agent_tick(&app_state, NEXT).await;
    assert!(
        !paused().await,
        "newer green agent commit must clear fleet pause"
    );
    let Work::Fleet(_) = &work else {
        panic!("expected fleet rollout for newer agent commit, got {work:?}");
    };
    let fresh = latest().await;
    assert_eq!(fresh.agent_sha.as_deref(), Some(NEXT));
    assert!(fresh.attempts.is_empty());
    run_fleet(&app_state, work, db::Status::Succeeded).await;
    assert_eq!(
        state().await.unwrap().last_rolled_out_agent_sha.as_deref(),
        Some(NEXT)
    );

    // Case 2: Pause again with `fleet_rollout_failed` on `HUB`, then land a strictly newer
    // verified green Hub commit `NEXT` -> clears the pause and admits `Work::Hub`.
    db::transaction(async |_| super::super::pause_fleet(HUB, Some("role.converge_failed")).await)
        .await
        .unwrap();
    assert!(paused().await);
    let work = check(&base, HUB, Some(NEXT), Some(NEXT)).await;
    assert!(
        !paused().await,
        "newer green Hub commit must clear fleet_rollout_failed pause"
    );
    let Work::Hub(op) = work else {
        panic!("expected Hub release admission for newer commit, got {work:?}");
    };
    let rec = records::by_operation(op.id).await.unwrap().unwrap();
    assert_eq!(rec.sha, NEXT);
}

#[laravel::test(app = testing_with_darwin_origin)]
async fn darwin_app_bundle_gate_blocks_pre_capable_mac_without_pausing_linux_and_allows_capable_macs(
    app: Application,
) {
    use crate::hub_release::macos_signing::auto::DARWIN_APP_BUNDLE_CAPABLE_COMMIT;
    use orbit_hub_core::release_assets::DARWIN_APP_BUNDLE_SOURCE;

    const PRE_A1_COMMIT: &str = "7777777777777777777777777777777777777777";
    const POST_A1_DESCENDANT: &str = "9999999999999999999999999999999999999999";

    record_serving().await;
    let mut app_state = (*hub_state(&app).await).clone();
    // Allow app-bundle source in test pin verification hook too.
    app_state.hooks.verify_darwin_agent_pin = Some(|_, version, release| {
        let version = version.to_owned();
        let release = release.clone();
        Box::pin(async move {
            let origin = orbit_hub_core::release_assets::AssetOrigin::configured()
                .expect("configured test origin");
            let expected = origin.pin_with_source(
                &version,
                Platform::DarwinArm64,
                DIGEST.into(),
                DARWIN_APP_BUNDLE_SOURCE,
            );
            if release != expected {
                return Err(crate::api::ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "tool.release_invalid",
                    "macOS agent pin does not match verified retained signed archive",
                ));
            }
            Ok(orbit_hub_core::release_assets::VerifiedDarwinPin {
                commit: version,
                release: expected,
                archive_bytes: 256,
                binary_sha256: DARWIN_BINARY_DIGEST.into(),
                binary_bytes: 128,
            })
        })
    });
    app_state.hooks.verify_darwin_app_bundle_capable = Some(|_, _, running| {
        let ok = running == DARWIN_APP_BUNDLE_CAPABLE_COMMIT || running == POST_A1_DESCENDANT;
        Box::pin(async move {
            if ok {
                Ok(())
            } else {
                Err(crate::api::ApiError::conflict(
                    "tool.darwin_app_bundle_unsupported",
                    "pre-A1 macOS agent refused",
                ))
            }
        })
    });

    change(Change::Enable).await.unwrap();
    register_baseline_mac(&app_state, CANARY_MAC_HOST).await;

    // Mark canary nick as already fixed-path migrated so only the app-bundle gate is under test.
    let now = Utc::now();
    let mut mig_op = operations::record(
        CANARY_MAC_HOST,
        operations::tools::UPDATE,
        json!({"manager": tools::AGENT_MANAGER, "package": tools::AGENT_PACKAGE, "desired_version": PRE_A1_COMMIT}),
    )
    .await
    .unwrap();
    mig_op.status = db::Status::Succeeded;
    mig_op.finished_at = Some(now);
    db::finish_operation(&mig_op).await.unwrap();
    record_migrated_audit_if_new(
        CANARY_MAC_HOST,
        PRE_A1_COMMIT,
        mig_op.id,
        json!({"outcome": "migrated", "node": CANARY_MAC_HOST, "source_commit": PRE_A1_COMMIT}),
    )
    .await
    .unwrap();

    let app_bundle_pin = || {
        ResolvedPin::darwin(
            test_origin().pin_with_source(
                AGENT,
                Platform::DarwinArm64,
                DIGEST.into(),
                DARWIN_APP_BUNDLE_SOURCE,
            ),
            DARWIN_BINARY_DIGEST.into(),
        )
    };
    assert!(app_bundle_pin().is_app_bundle());

    let set_nick_running = |running_sha: &str| {
        let mut hb = app_state.presence.online_agent(CANARY_MAC_HOST).unwrap();
        hb.runtime_version = Some(running_sha.to_owned());
        app_state
            .presence
            .test_put_agent(CANARY_MAC_HOST, hb, Utc::now());
    };

    // 1. Pre-A1 Mac (`PRE_A1_COMMIT` -> Ineligible): blocked cleanly, 0 tool.update dispatched, not paused!
    set_nick_running(PRE_A1_COMMIT);
    let w = tick_with_signing_gates(
        &app_state,
        || Some(HUB.to_owned()),
        async |_, _| {
            Ok(Inspection {
                head: AGENT.into(),
                green: None,
            })
        },
        async |_| Ok(Some(AGENT.into())),
        async |_, _| Ok(app_bundle_pin()),
        async |_| Ok(MigrationEligibility::Eligible),
        async |running| {
            assert_eq!(running, PRE_A1_COMMIT);
            Ok(MigrationEligibility::Ineligible)
        },
        async |_, _| Ok(macos_auto::ReconcileOutcome::Idle),
        async |_, _| Ok(ios_auto::IosDeliveryReconcileOutcome::idle()),
    )
    .await
    .unwrap();
    assert!(matches!(w, Work::WaitForMacosRollout { .. }));
    assert_eq!(count_tool_updates(CANARY_MAC_HOST, AGENT).await, 0);
    assert!(!paused().await);

    // 2. Transient ancestry error (`RetryableError`): schedules retry without dispatching or pausing!
    let w = tick_with_signing_gates(
        &app_state,
        || Some(HUB.to_owned()),
        async |_, _| {
            Ok(Inspection {
                head: AGENT.into(),
                green: None,
            })
        },
        async |_| Ok(Some(AGENT.into())),
        async |_, _| Ok(app_bundle_pin()),
        async |_| Ok(MigrationEligibility::Eligible),
        async |_| Ok(MigrationEligibility::RetryableError),
        async |_, _| Ok(macos_auto::ReconcileOutcome::Idle),
        async |_, _| Ok(ios_auto::IosDeliveryReconcileOutcome::idle()),
    )
    .await
    .unwrap();
    assert!(matches!(
        w,
        Work::WaitForMacosRollout {
            deadline: Some(_),
            ..
        }
    ));
    assert_eq!(count_tool_updates(CANARY_MAC_HOST, AGENT).await, 0);
    assert!(!paused().await);

    // 3. Exact `DARWIN_APP_BUNDLE_CAPABLE_COMMIT` (`858c6883...`): allowed via fast path (zero ancestry calls) and dispatches .zip tool.update!
    set_nick_running(DARWIN_APP_BUNDLE_CAPABLE_COMMIT);
    let w = tick_with_signing_gates(
        &app_state,
        || Some(HUB.to_owned()),
        async |_, _| {
            Ok(Inspection {
                head: AGENT.into(),
                green: None,
            })
        },
        async |_| Ok(Some(AGENT.into())),
        async |_, _| Ok(app_bundle_pin()),
        async |_| Ok(MigrationEligibility::Eligible),
        async |_| {
            panic!(
                "exact DARWIN_APP_BUNDLE_CAPABLE_COMMIT must succeed without external ancestry call"
            )
        },
        async |_, _| Ok(macos_auto::ReconcileOutcome::Idle),
        async |_, _| Ok(ios_auto::IosDeliveryReconcileOutcome::idle()),
    )
    .await
    .unwrap();
    assert!(matches!(w, Work::WaitForMacosRollout { .. }));
    assert_eq!(count_tool_updates(CANARY_MAC_HOST, AGENT).await, 1);
    let op = latest_tool_update(CANARY_MAC_HOST, AGENT).await;
    let nick_tool_after_dispatch =
        tools::find(CANARY_MAC_HOST, tools::ORBIT_MANAGER, tools::AGENT_PACKAGE)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(
        nick_tool_after_dispatch
            .release
            .as_ref()
            .map(|rel| rel.source.as_str()),
        Some(DARWIN_APP_BUNDLE_SOURCE)
    );

    // Wait for nick's update to settle, then verify a proven descendant (`POST_A1_DESCENDANT`) on
    // `mini` is also allowed when ancestry hook returns Eligible!
    let _ = operations::wait_settled(&app_state, op.id, Duration::from_secs(10))
        .await
        .unwrap();
    let mut releases = app_state.locks.releases(None);
    while app_state
        .locks
        .held(&orbit_hub_core::testing::node_lock(CANARY_MAC_HOST).await)
    {
        if !releases.next().await {
            break;
        }
    }

    // Mark nick healthy on AGENT and register mini on POST_A1_DESCENDANT.
    let nick_tool = tools::find(CANARY_MAC_HOST, tools::ORBIT_MANAGER, tools::AGENT_PACKAGE)
        .await
        .unwrap()
        .unwrap();
    tools::set_intent(
        nick_tool.id,
        Some(AGENT),
        None,
        Some(&app_bundle_pin().release),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();
    tools::set_installed(
        nick_tool.id,
        Some(AGENT),
        Some(DARWIN_BINARY_DIGEST),
        Utc::now(),
    )
    .await
    .unwrap();
    let mut nick_hb = app_state.presence.online_agent(CANARY_MAC_HOST).unwrap();
    nick_hb.runtime_version = Some(AGENT.into());
    nick_hb.sha256 = Some(DARWIN_BINARY_DIGEST.into());
    app_state
        .presence
        .test_put_agent(CANARY_MAC_HOST, nick_hb, Utc::now());

    register_baseline_mac(&app_state, SIGNING_HOST).await;
    let mut mini_mig_op = operations::record(
        SIGNING_HOST,
        operations::tools::UPDATE,
        json!({"manager": tools::AGENT_MANAGER, "package": tools::AGENT_PACKAGE, "desired_version": POST_A1_DESCENDANT}),
    )
    .await
    .unwrap();
    mini_mig_op.status = db::Status::Succeeded;
    mini_mig_op.finished_at = Some(Utc::now());
    db::finish_operation(&mini_mig_op).await.unwrap();
    record_migrated_audit_if_new(
        SIGNING_HOST,
        POST_A1_DESCENDANT,
        mini_mig_op.id,
        json!({"outcome": "migrated", "node": SIGNING_HOST, "source_commit": POST_A1_DESCENDANT}),
    )
    .await
    .unwrap();
    let mut mini_hb = app_state.presence.online_agent(SIGNING_HOST).unwrap();
    mini_hb.runtime_version = Some(POST_A1_DESCENDANT.into());
    app_state
        .presence
        .test_put_agent(SIGNING_HOST, mini_hb, Utc::now());

    let w = tick_with_signing_gates(
        &app_state,
        || Some(HUB.to_owned()),
        async |_, _| {
            Ok(Inspection {
                head: AGENT.into(),
                green: None,
            })
        },
        async |_| Ok(Some(AGENT.into())),
        async |_, _| Ok(app_bundle_pin()),
        async |_| Ok(MigrationEligibility::Eligible),
        async |running| {
            assert_eq!(running, POST_A1_DESCENDANT);
            Ok(MigrationEligibility::Eligible)
        },
        async |_, _| Ok(macos_auto::ReconcileOutcome::Idle),
        async |_, _| Ok(ios_auto::IosDeliveryReconcileOutcome::idle()),
    )
    .await
    .unwrap();
    assert!(matches!(w, Work::WaitForMacosRollout { .. }));
    assert_eq!(count_tool_updates(SIGNING_HOST, AGENT).await, 1);
}

#[laravel::test(app = testing_with_darwin_origin)]
async fn fleet_macos_update_queues_in_fifo_behind_shared_reader_and_defers_pin_until_settled(
    app: Application,
) {
    use crate::hub_release::macos_signing::auto::DARWIN_APP_BUNDLE_CAPABLE_COMMIT;

    let base = hub_state(&app).await;
    let scripts = script(&[]);
    let app_state = scripted(&base, &scripts);
    record_serving().await;
    change(Change::Enable).await.unwrap();
    db::sql("UPDATE hub_fleet_rollout SET last_rolled_out_hub_sha = ?1 WHERE id = 1")
        .unwrap()
        .bind(HUB)
        .update()
        .await
        .unwrap();
    register_baseline_mac(&app_state, CANARY_MAC_HOST).await;

    // Seed nick as already migrated and running a pre-AGENT commit.
    let mut mig_op = operations::record(
        CANARY_MAC_HOST,
        operations::tools::UPDATE,
        json!({"manager": tools::AGENT_MANAGER, "package": tools::AGENT_PACKAGE, "desired_version": DARWIN_APP_BUNDLE_CAPABLE_COMMIT}),
    )
    .await
    .unwrap();
    mig_op.status = db::Status::Succeeded;
    mig_op.finished_at = Some(Utc::now());
    db::finish_operation(&mig_op).await.unwrap();
    record_migrated_audit_if_new(
        CANARY_MAC_HOST,
        DARWIN_APP_BUNDLE_CAPABLE_COMMIT,
        mig_op.id,
        json!({"outcome": "migrated", "node": CANARY_MAC_HOST, "source_commit": DARWIN_APP_BUNDLE_CAPABLE_COMMIT}),
    )
    .await
    .unwrap();
    let mut nick_hb = app_state.presence.online_agent(CANARY_MAC_HOST).unwrap();
    nick_hb.runtime_version = Some(DARWIN_APP_BUNDLE_CAPABLE_COMMIT.into());
    app_state
        .presence
        .test_put_agent(CANARY_MAC_HOST, nick_hb, Utc::now());

    // Start an active Shared `instance.create` reader on `nick`.
    let shared_op = operations::record(
        CANARY_MAC_HOST,
        operations::kinds::instances::CREATE,
        json!({"instance_id": 777}),
    )
    .await
    .unwrap();
    assert_eq!(shared_op.status, db::Status::Running);
    let tool_before = tools::find(CANARY_MAC_HOST, tools::ORBIT_MANAGER, tools::AGENT_PACKAGE)
        .await
        .unwrap()
        .unwrap();

    // Run fleet tick: macOS update MUST admit into Hub FIFO (`status: "queued"`) behind
    // `shared_op` WITHOUT mutating the Tool's desired_version/release/status!
    let w = tick_with_signing_gates(
        &app_state,
        || Some(HUB.to_owned()),
        async |_, _| {
            Ok(Inspection {
                head: AGENT.into(),
                green: None,
            })
        },
        async |_| Ok(Some(AGENT.into())),
        async |sha, _| {
            Ok(ResolvedPin::darwin(
                test_origin().pin(&sha, Platform::DarwinArm64, DIGEST.into()),
                DARWIN_BINARY_DIGEST.into(),
            ))
        },
        async |_| Ok(MigrationEligibility::Eligible),
        async |_| Ok(MigrationEligibility::Eligible),
        async |_, _| Ok(macos_auto::ReconcileOutcome::Idle),
        async |_, _| Ok(ios_auto::IosDeliveryReconcileOutcome::idle()),
    )
    .await
    .unwrap();
    assert!(
        matches!(w, Work::WaitForMacosRollout { .. }),
        "expected WaitForMacosRollout wait handle, got {w:?}"
    );

    let queued_ops = load_macos_target_ops(CANARY_MAC_HOST, AGENT).await.unwrap();
    assert_eq!(queued_ops.len(), 1, "expected one queued macOS tool.update");
    let update_op = &queued_ops[0];
    assert_eq!(
        update_op.status,
        db::Status::Queued,
        "macOS fleet update must queue behind active Shared work"
    );

    // Waiting must precede Tool pin mutation and order dispatch.
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    let tool_while_waiting = tools::get(tool_before.id).await.unwrap().unwrap();
    assert_eq!(tool_while_waiting.status, "installed");
    assert_eq!(
        tool_while_waiting.desired_version, tool_before.desired_version,
        "macOS Tool pin must stay untouched while waiting in FIFO"
    );

    // A later Shared reader on `nick` MUST queue behind the waiting macOS update (no overtaking!).
    let later_reader = operations::record(
        CANARY_MAC_HOST,
        operations::kinds::instances::CREATE,
        json!({"instance_id": 778}),
    )
    .await
    .unwrap();
    assert_eq!(
        later_reader.status,
        db::Status::Queued,
        "later macOS reader must not overtake queued macOS agent update"
    );

    // Finish the first Shared reader: macOS update acquires Exclusive and runs!
    let mut done_shared = shared_op;
    done_shared.status = db::Status::Succeeded;
    done_shared.finished_at = Some(Utc::now());
    db::finish_operation(&done_shared).await.unwrap();

    let settled = operations::wait_settled(&app_state, update_op.id, Duration::from_secs(10))
        .await
        .unwrap();
    assert!(
        !settled.status.is_open(),
        "macOS update should run and settle once earlier Shared reader finishes: {settled:?}"
    );
    assert!(
        app_state.locks.operation_granted(later_reader.id),
        "later reader must be promoted once macOS update finishes"
    );
}

/// Finding 1 regression: after an exclusive busy claim A clears on a node that still has a long
/// Shared operation B running, `wait_until_available` wakes immediately (never stalling for B to
/// vanish), fleet rollout queues in Hub FIFO behind B without mutating pins, and a later Shared
/// reader C cannot overtake the queued fleet rollout.
#[laravel::test(app = testing)]
async fn fleet_wait_until_available_wakes_when_exclusive_clears_and_queues_behind_long_shared(
    app: Application,
) {
    let base = hub_state(&app).await;
    let scripts = script(&[]);
    let app_state = scripted(&base, &scripts);
    record_serving().await;
    change(Change::Enable).await.unwrap();
    db::sql("UPDATE hub_fleet_rollout SET last_rolled_out_hub_sha = ?1 WHERE id = 1")
        .unwrap()
        .bind(HUB)
        .update()
        .await
        .unwrap();
    node(&app_state, "beast", &["app-dev"], true).await;

    // 1. Exclusive Claim A holds `beast` -> fleet rollout returns `Work::Busy`.
    let claim_a = app_state
        .locks
        .try_claim([orbit_hub_core::testing::node_lock("beast").await])
        .unwrap();
    let busy = agent_tick(&app_state, AGENT).await;
    let Work::Busy(nodes) = busy else {
        panic!("expected Work::Busy while exclusive Claim A holds beast, got {busy:?}");
    };
    assert_eq!(nodes, vec!["beast".to_owned()]);

    // 2. Long Shared operation B arrives behind Claim A (queued until A drops).
    let shared_b = operations::record(
        "beast",
        operations::kinds::instances::DEPLOY,
        json!({"instance_id": 106, "commit": HUB}),
    )
    .await
    .unwrap();
    assert_eq!(shared_b.status, db::Status::Queued);

    // 3. Start `wait_until_available`, then drop Claim A while Shared B stays open and running!
    let wait_gw = app_state.clone();
    let wait_nodes = nodes.clone();
    let waiter =
        laravel::task::spawn(async move { wait_until_available(&wait_gw, &wait_nodes).await });
    tokio::task::yield_now().await;
    assert!(!waiter.is_finished(), "must wait while Claim A is held");

    drop(claim_a);
    assert!(
        app_state.locks.operation_granted(shared_b.id),
        "Shared B should be granted immediately when Claim A drops"
    );
    tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("wait_until_available must wake when Claim A clears even while Shared B runs")
        .unwrap()
        .unwrap();

    // 4. Fleet rollout now admits into Hub FIFO (`status: "queued"`) behind Shared B without pins!
    let work = agent_tick(&app_state, AGENT).await;
    let Work::Fleet(admitted) = work else {
        panic!("expected Work::Fleet queued behind Shared B, got {work:?}");
    };
    assert_eq!(admitted.operation.status, db::Status::Queued);
    assert!(
        tool("beast").await.release.is_none(),
        "fleet pin must remain deferred while queued behind Shared B"
    );
    let fleet_op_id = admitted.operation.id;
    admitted.start(&app_state);

    // 5. Later Shared reader C arrives and MUST NOT pass the queued fleet rollout.
    let shared_c = operations::record(
        "beast",
        operations::kinds::instances::DEPLOY,
        json!({"instance_id": 107, "commit": HUB}),
    )
    .await
    .unwrap();
    assert_eq!(
        shared_c.status,
        db::Status::Queued,
        "later Shared reader C must queue behind waiting fleet rollout"
    );
    assert!(!app_state.locks.operation_granted(shared_c.id));

    // 6. Finish Shared B -> fleet converge acquires Exclusive and completes -> Shared C promotes!
    let mut done_b = shared_b;
    done_b.status = db::Status::Succeeded;
    done_b.finished_at = Some(Utc::now());
    db::finish_operation(&done_b).await.unwrap();

    let settled = operations::wait_settled(&app_state, fleet_op_id, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(settled.status, db::Status::Succeeded, "{settled:?}");
    assert!(
        app_state.locks.operation_granted(shared_c.id),
        "Shared C must promote once fleet rollout finishes"
    );
}

/// Records a settled `tool.update` of `node`'s agent to `sha` that failed with `code`.
async fn failed_macos_update(node_name: &str, sha: &str, code: &str) {
    let agent = tool(node_name).await;
    let mut op = operations::record(
        node_name,
        operations::tools::UPDATE,
        json!({
            "tool_id": agent.id,
            "manager": tools::AGENT_MANAGER,
            "package": tools::AGENT_PACKAGE,
            "desired_version": sha,
        }),
    )
    .await
    .unwrap();
    op.status = db::Status::Failed;
    op.error_code = Some(code.into());
    op.finished_at = Some(Utc::now() - TimeDelta::seconds(10));
    db::finish_operation(&op).await.unwrap();
    tools::set_failed(agent.id, "update", code, Utc::now())
        .await
        .unwrap();
}

/// One agent-only pass toward [`AGENT`], or toward a newer verified green Hub commit when
/// `green` is set, with signed Darwin and Linux pins available.
async fn mac_pass(app_state: &AppState, green: Option<&str>) -> Work {
    tick_with_signing(
        app_state,
        || Some(HUB.to_owned()),
        async |_, _| {
            Ok(Inspection {
                head: green.unwrap_or(AGENT).into(),
                green: green.map(str::to_owned),
            })
        },
        async |_| Ok(Some(AGENT.into())),
        async |sha, platform| Ok(platform_resolved_pin(&sha, platform)),
        async |_| Ok(MigrationEligibility::Eligible),
        async |_, _| Ok(macos_auto::ReconcileOutcome::Idle),
        async |_, _| Ok(ios_auto::IosDeliveryReconcileOutcome::idle()),
    )
    .await
    .unwrap()
}

#[laravel::test(app = testing_with_darwin_origin)]
async fn a_terminal_canary_install_failure_pauses_rollout_durably(app: Application) {
    with_test_canary_mac_nodes(&[CANARY_MAC_HOST], async {
        record_serving().await;
        let app_state = hub_state(&app).await;
        change(Change::Enable).await.unwrap();
        node(&app_state, "prod1", &[], true).await;
        register_baseline_mac(&app_state, CANARY_MAC_HOST).await;
        register_baseline_mac(&app_state, SIGNING_HOST).await;
        // The canary's install of AGENT failed its health check: a terminal failure.
        failed_macos_update(CANARY_MAC_HOST, AGENT, "tool.agent_health_check_failed").await;

        assert!(matches!(mac_pass(&app_state, None).await, Work::Idle));

        let state = super::super::state().await.unwrap();
        let pause = state.pause.as_ref().expect("a terminal Mac failure pauses");
        assert_eq!(pause.reason, super::super::PauseReason::MacInstallFailed);
        assert_eq!(pause.node.as_deref(), Some(CANARY_MAC_HOST));
        assert_eq!(pause.sha, AGENT);
        assert_eq!(
            pause.error_code.as_deref(),
            Some("tool.agent_health_check_failed")
        );
        assert!(!state.running());
        assert!(
            !state.can_auto_heal_fleet_pause(),
            "a green main webhook must not wake a Mac install pause"
        );
        // Neither the next Mac nor Linux took the build.
        assert_eq!(count_tool_updates(SIGNING_HOST, AGENT).await, 0);
        assert_eq!(count_tool_updates(CANARY_MAC_HOST, AGENT).await, 1);
        assert_eq!(converges().await, 0);
        assert_ne!(tool("prod1").await.desired_version.as_deref(), Some(AGENT));

        // The pause lives in the database, so every later pass (a periodic tick, a webhook wake, or
        // the first pass after a Hub restart) reads it back and stays idle, even when a strictly
        // newer verified green commit arrives.
        let revision = state.revision;
        for green in [None, Some(NEXT)] {
            assert!(matches!(mac_pass(&app_state, green).await, Work::Idle));
            let after = super::super::state().await.unwrap();
            assert_eq!(after.revision, revision, "nothing moved");
            assert_eq!(
                after.pause.unwrap().reason,
                super::super::PauseReason::MacInstallFailed
            );
        }
        // A later Linux fleet failure cannot replace it with an auto-healable pause, and the
        // auto-heal path refuses to clear it.
        db::transaction(async |_| super::super::pause_fleet(HUB, Some("operator")).await)
            .await
            .unwrap();
        assert!(!super::super::clear_fleet_pause(revision).await.unwrap());
        assert_eq!(
            super::super::state().await.unwrap().pause.unwrap().reason,
            super::super::PauseReason::MacInstallFailed
        );
        assert_eq!(count_tool_updates(SIGNING_HOST, AGENT).await, 0);
        assert_eq!(converges().await, 0);

        // The operator resume is the only way out; the same unresolved failure pauses again before
        // the next Mac takes the build.
        change(Change::Resume).await.unwrap();
        assert!(matches!(mac_pass(&app_state, None).await, Work::Idle));
        assert_eq!(
            super::super::state().await.unwrap().pause.unwrap().reason,
            super::super::PauseReason::MacInstallFailed
        );
        assert_eq!(count_tool_updates(SIGNING_HOST, AGENT).await, 0);
        assert_eq!(converges().await, 0);
    })
    .await;
}

#[laravel::test(app = testing_with_darwin_origin)]
async fn a_mac_install_pause_escalates_an_auto_healable_fleet_pause(app: Application) {
    record_serving().await;
    let app_state = hub_state(&app).await;
    change(Change::Enable).await.unwrap();
    db::transaction(async |_| super::super::pause_fleet(HUB, Some("operator")).await)
        .await
        .unwrap();
    assert!(
        db::transaction(async |_| {
            super::super::pause_mac_install(
                CANARY_MAC_HOST,
                AGENT,
                "macos_app_install.verify_failed",
            )
            .await
        })
        .await
        .unwrap()
    );
    let state = super::super::state().await.unwrap();
    assert_eq!(
        state.pause.as_ref().unwrap().reason,
        super::super::PauseReason::MacInstallFailed
    );
    assert!(!state.can_auto_heal_fleet_pause());
    let (status, body) = call(
        &app_state,
        Method::GET,
        "/api/v1/hub/release-automation",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["pause"]["reason"], "mac_install_failed");
    assert_eq!(body["data"]["pause"]["node"], CANARY_MAC_HOST);
    assert_eq!(
        body["data"]["pause"]["error_code"],
        "macos_app_install.verify_failed"
    );
}

#[laravel::test(app = testing_with_darwin_origin)]
async fn a_busy_mac_defers_without_spending_the_retry_budget_or_pausing(app: Application) {
    record_serving().await;
    let app_state = hub_state(&app).await;
    change(Change::Enable).await.unwrap();
    register_baseline_mac(&app_state, CANARY_MAC_HOST).await;
    for _ in 0..MAX_INTERRUPTED_MACOS_RETRIES + 1 {
        failed_macos_update(CANARY_MAC_HOST, AGENT, BUSY_SWAP).await;
    }
    let action = plan_macos_node_action(
        &app_state,
        &tool(CANARY_MAC_HOST).await,
        AGENT,
        DIGEST,
        DARWIN_BINARY_DIGEST,
        MigrationEligibility::Eligible,
    )
    .await
    .unwrap();
    assert_eq!(action, MacosNodeAction::DispatchUpdate { pass2: false });

    let work = mac_pass(&app_state, None).await;
    assert!(!paused().await, "a busy Mac never pauses rollout: {work:?}");
    assert_eq!(
        count_tool_updates(CANARY_MAC_HOST, AGENT).await,
        MAX_INTERRUPTED_MACOS_RETRIES + 2,
        "the busy node retries"
    );
}

async fn arm_linux_node(app_state: &AppState, name: &str, roles: &[&str], online: bool) {
    use orbit_proto::role_settings::{LinuxArchitecture, RoleSettings};

    let now = Utc::now();
    db::insert_node_with_settings(
        name,
        "host",
        &[],
        &RoleSettings {
            linux_architecture: Some(LinuxArchitecture::Aarch64),
            ..RoleSettings::default()
        },
        None,
        now,
    )
    .await
    .unwrap();
    for role in roles {
        db::set_role(name, role, "active", now).await.unwrap();
    }
    if online {
        let mut heartbeat = crate::presence::test_beat(name);
        heartbeat.seal_key = app_state.bus.agent().unwrap().seal_key(name);
        db::record_seal_key(name, &heartbeat.seal_key)
            .await
            .unwrap();
        app_state.presence.test_put(heartbeat, now);
    }
}

#[laravel::test(app = testing_with_darwin_origin)]
async fn mixed_linux_x86_arm64_and_macos_fleet_rollout_pins_each_architecture_distinctly(
    app: Application,
) {
    record_serving().await;
    let app_state = hub_state(&app).await;
    change(Change::Enable).await.unwrap();
    node(&app_state, "x86-web", &[], true).await;
    arm_linux_node(&app_state, "arm-web", &[], true).await;
    mac(&app_state, "mac1", true).await;
    // Seed a wrong-architecture x86_64 Hub pin at AGENT on arm-web to prove outdated() repins it.
    let arm_tool = tool("arm-web").await;
    tools::set_intent(
        arm_tool.id,
        Some(AGENT),
        None,
        Some(&platform_pin(AGENT, Platform::LinuxX86_64)),
        "installed",
        Utc::now(),
    )
    .await
    .unwrap();

    let agent = app_state.bus.agent().unwrap();
    agent.hold_kind(action::TOOL_UPDATE);
    let resolved = Mutex::new(Vec::new());
    let Work::Fleet(rollout) = agent_pass(&app_state, true, &resolved).await else {
        panic!("mixed Linux x86_64 + aarch64 fleet needs a converge rollout");
    };
    let mut resolved = resolved.into_inner().unwrap();
    resolved.sort_by_key(|platform| platform.as_str());
    assert_eq!(
        resolved,
        [
            Platform::DarwinArm64,
            Platform::LinuxAarch64,
            Platform::LinuxX86_64,
        ]
    );
    assert_eq!(
        rollout.operation.input["nodes"],
        json!(["arm-web", "x86-web"])
    );
    for (name, platform) in [
        ("x86-web", Platform::LinuxX86_64),
        ("arm-web", Platform::LinuxAarch64),
        ("mac1", Platform::DarwinArm64),
    ] {
        let recorded = tool(name).await;
        assert_eq!(recorded.desired_version.as_deref(), Some(AGENT), "{name}");
        assert_eq!(
            recorded.release,
            Some(platform_pin(AGENT, platform)),
            "{name}"
        );
    }
    let id = rollout.operation.id;
    rollout.start(&app_state);
    finish(&app_state, id, db::Status::Succeeded).await;
}

#[laravel::test(app = testing_with_darwin_origin)]
async fn arm64_only_fleet_resolves_only_linux_aarch64_and_never_falls_back_to_x86(
    app: Application,
) {
    record_serving().await;
    let app_state = hub_state(&app).await;
    change(Change::Enable).await.unwrap();
    arm_linux_node(&app_state, "arm-web", &[], true).await;

    let resolved = Mutex::new(Vec::new());
    let work = tick(
        &app_state,
        || Some(HUB.to_owned()),
        async |_, _| {
            Ok(Inspection {
                head: AGENT.into(),
                green: None,
            })
        },
        async |_| Ok(Some(AGENT.into())),
        async |_sha, platform| {
            resolved.lock().unwrap().push(platform);
            Err(crate::api::ApiError::new(
                StatusCode::NOT_FOUND,
                "hub.agent_asset_missing",
                "No linux-aarch64 agent build exists for this commit.",
            ))
        },
    )
    .await
    .unwrap();
    assert!(matches!(work, Work::Idle), "{work:?}");
    assert_eq!(resolved.into_inner().unwrap(), [Platform::LinuxAarch64]);
    let failed = state().await.unwrap().latest.unwrap();
    assert_eq!(failed.status, Status::Failed);
    assert_eq!(
        failed.error_code.as_deref(),
        Some("hub.agent_asset_missing")
    );
    assert!(tool("arm-web").await.release.is_none());
}

#[laravel::test(app = testing_with_darwin_origin)]
async fn deferred_fifo_mixed_linux_fleet_rollout_applies_per_architecture_pins(app: Application) {
    record_serving().await;
    let app_state = hub_state(&app).await;
    change(Change::Enable).await.unwrap();
    node(&app_state, "x86-web", &[], true).await;
    arm_linux_node(&app_state, "arm-web", &[], true).await;

    // Hold shared work on x86-web so fleet admission queues in Hub FIFO and persists deferred_agent_pin.
    let mut shared = operations::record(
        "x86-web",
        operations::kinds::instances::DEPLOY,
        json!({"instance_id": 106, "commit": AGENT}),
    )
    .await
    .unwrap();
    assert_eq!(shared.status, db::Status::Running);

    let resolved = Mutex::new(Vec::new());
    let Work::Fleet(rollout) = agent_pass(&app_state, true, &resolved).await else {
        panic!("expected queued fleet rollout");
    };
    assert_eq!(rollout.operation.status, db::Status::Queued);
    assert!(tool("x86-web").await.release.is_none());
    assert!(tool("arm-web").await.release.is_none());

    // Finish the earlier shared operation so the queued fleet converge runs and applies both pins.
    let id = rollout.operation.id;
    rollout.start(&app_state);
    shared.status = db::Status::Succeeded;
    shared.finished_at = Some(Utc::now());
    db::finish_operation(&shared).await.unwrap();
    finish(&app_state, id, db::Status::Succeeded).await;

    assert_eq!(
        tool("x86-web").await.release,
        Some(platform_pin(AGENT, Platform::LinuxX86_64))
    );
    assert_eq!(
        tool("arm-web").await.release,
        Some(platform_pin(AGENT, Platform::LinuxAarch64))
    );
}
