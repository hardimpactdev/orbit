use super::*;
use crate::{
    api::{
        instances::replicas::refresh_enabled,
        tests::{finished, operation_count},
    },
    db::{clusters, replicas::Stage},
};
use orbit_proto::action;

/// A requested commit that makes the fake agent retake the seed of the unchanged commit `abc1234`.
const RETAKE: &str = "1111111111111111111111111111111111111111";
/// A requested commit that makes the fake agent report the seed phase as skipped.
const SKIP_SEED: &str = "5555555555555555555555555555555555555555";

/// A 40-digit commit for whose seed both fake agents know the source's shared stage.
fn shared(n: u8) -> String {
    format!("8{n:039}")
}
/// A commit for whose seed only the fake source agent does.
fn older_destination(n: u8) -> String {
    format!("9{n:039}")
}

fn replica_app() -> Application {
    crate::app::testing_with(|s| {
        s.hooks.refresh_replicas = Some(crate::api::instances::replicas::refresh);
        s.hooks.retry_replicas = Some(crate::api::instances::replicas::retry_on);
        s.hooks.retry_deferred_replicas = Some(crate::api::instances::replicas::retry_deferred_all);
        let stale_stage_receipt = std::sync::atomic::AtomicBool::new(true);
        let fail_retire = std::sync::atomic::AtomicBool::new(true);
        let agent = crate::bus::fake::Agent::new(move |kind, p| {
            let mut identity = json!({"container":"c".repeat(64),"inner":null});
            if p["plan"]["nested"].is_object() {
                identity["inner"] = json!("a".repeat(64));
            }
            let snapshot = p["plan"]["snapshot"].as_str().unwrap_or_default();
            let (new, source_only) = (
                snapshot.starts_with("seed-8"),
                snapshot.starts_with("seed-9"),
            );
            Ok(match kind {
                action::INSTANCE_REPLICA => match p["action"]["step"].as_str().unwrap() {
                    "probe" if new => {
                        assert_eq!(p["action"]["inner_ancestors"], true);
                        json!({"address":"192.168.42.11","root_transfer":"stage_refresh",
                            "inner_transfer":"zfs_refresh","inner_ancestors":true})
                    }
                    "offer" if new || source_only => {
                        assert_eq!(p["action"]["part"], "container");
                        json!({"sealed":"fixture","operation":"root","stage_inner":true,"shared_stage":true})
                    }
                    "stage_inner" if new || source_only => {
                        let refresh = p["action"]["inner_ancestors"].is_array();
                        assert!(p["action"]["inner_base_snapshot"].is_null());
                        json!({"generation":p["plan"]["generation"],"snapshot_digest":"a".repeat(64),
                            "inner_transfer":refresh.then_some("zfs_refresh")})
                    }
                    "offer_staged_inner" if new || source_only => {
                        json!({"sealed":"fixture","operation":"inner",
                            "inner_transfer":p["action"]["staged"]["inner_transfer"]})
                    }
                    "cleanup_shared_source_stage" => {
                        json!({"generation":p["plan"]["generation"],"shared_stage_removed":true})
                    }
                    "cleanup"
                        if p["action"]["expected"].is_object()
                            && p["plan"]["snapshot"] == "seed-1111111"
                            && fail_retire.swap(false, std::sync::atomic::Ordering::Relaxed) =>
                    {
                        return Err(orbit_proto::ActionError::coded(
                            "incus.volume_in_use",
                            "busy",
                        ));
                    }
                    "cleanup" => json!({"generation":p["plan"]["generation"]}),
                    "cleanup_source_stage"
                        if p["plan"]["snapshot"] != "seed-0000006"
                            && stale_stage_receipt
                                .swap(false, std::sync::atomic::Ordering::Relaxed) =>
                    {
                        json!({"generation":p["plan"]["generation"]})
                    }
                    step @ ("cleanup_source_stage" | "cleanup_destination_stage") => {
                        json!({"generation":p["plan"]["generation"],"stage_removed":true,"source":step=="cleanup_source_stage"})
                    }
                    "remove_root_stage"
                        if p["plan"]["destination"] == "broken"
                            && stale_stage_receipt
                                .swap(false, std::sync::atomic::Ordering::Relaxed) =>
                    {
                        json!({"generation":p["plan"]["generation"],"stage_removed":true,"source":false})
                    }
                    "remove_root_stage" => {
                        json!({"generation":p["plan"]["generation"],"root_stage_removed":true})
                    }
                    "probe" if p["plan"]["snapshot"] == "seed-0000005" => {
                        assert_eq!(p["action"]["root_transfer"], "stage_refresh");
                        json!({"address":"192.168.42.11","root_transfer":"stage_refresh"})
                    }
                    "probe" if p["action"]["inner_transfer"] == "zfs_refresh" => {
                        match p["plan"]["snapshot"].as_str() {
                            Some("seed-0000001") => json!("192.168.42.11"), // Old destination
                            Some("seed-0000004" | "seed-0000006" | "seed-0000007") => {
                                json!({"address":"192.168.42.11","root_transfer":"stage_refresh","inner_transfer":"zfs_refresh"})
                            }
                            Some("seed-0000002") => json!({"address":"192.168.42.11"}), // Non-ZFS
                            _ => json!({"address":"192.168.42.11","inner_transfer":"zfs_refresh"}),
                        }
                    }
                    "probe" => json!("192.168.42.11"),
                    "inspect" => identity,
                    "offer"
                        if p["action"]["part"] == "inner"
                            && p["action"]["inner_transfer"] == "zfs_refresh"
                            && p["plan"]["snapshot"] != "seed-0000003" =>
                    {
                        json!({"sealed":"fixture","operation":"fixture","inner_transfer":"zfs_refresh"})
                    }
                    "stage_inner" => json!({
                        "generation":p["plan"]["generation"], "inner_transfer":"zfs_refresh",
                        "snapshot_digest":"a".repeat(64), "zfs_lock":{"wait_ms":5,"hold_ms":70}
                    }),
                    "offer_staged_inner" => {
                        assert_eq!(p["action"]["staged"]["generation"], p["plan"]["generation"]);
                        json!({"sealed":"fixture","operation":"inner","inner_transfer":"zfs_refresh",
                            "zfs_lock":{"wait_ms":1,"hold_ms":0}})
                    }
                    "pull_inner_refresh" if p["plan"]["snapshot"] == "seed-0000006" => {
                        json!({"generation":p["plan"]["generation"],"zfs_lock":{"wait_ms":0,"hold_ms":9}})
                    }
                    "offer" if p["plan"]["snapshot"] == "seed-0000004" => {
                        json!({"sealed":"fixture","operation":"root","concurrent_parts":true})
                    }
                    "offer"
                        if matches!(
                            p["plan"]["snapshot"].as_str(),
                            Some("seed-0000006" | "seed-0000007")
                        ) =>
                    {
                        json!({"sealed":"fixture","operation":"root","stage_inner":true})
                    }
                    "pull_root_refresh" if p["plan"]["snapshot"] == "seed-0000007" => {
                        return Err(orbit_proto::ActionError::coded(
                            "incus.api_failed",
                            "root failed",
                        ));
                    }
                    "offer" => json!({"sealed":"fixture","operation":"fixture"}),
                    "verify" if p["plan"]["destination"] == "broken" => {
                        identity["inner"] = Value::Null;
                        json!({"generation":p["plan"]["generation"],"identity":identity})
                    }
                    "verify" => json!({"generation":p["plan"]["generation"],"identity":identity}),
                    "pull" | "pull_root_refresh"
                        if p["plan"]["destination"] == "broken"
                            && p["plan"]["nested"].is_null() =>
                    {
                        return Err(orbit_proto::ActionError::coded(
                            "incus.api_failed",
                            "volume failed",
                        ));
                    }
                    _ => json!({}),
                },
                action::INSTANCE_CREATE if p["instance_name"] == idb::ARM_DEFAULT => {
                    let commit = p["build_commit"].as_str().unwrap();
                    assert!(p["source"].is_null());
                    assert_eq!(p["seed"], true);
                    json!({"container":format!("instance-{}",p["instance_id"]),"address":"10.253.0.36",
                        "branch":p["branch"],"commit":commit,"seed":{"snapshot":format!("seed-{commit}")},
                        "conn":{"environment_id":format!("env-{}",p["instance_id"])},"started":[]})
                }
                action::INSTANCE_DEPLOY if p["instance_name"] == idb::ARM_DEFAULT => {
                    let commit = p["commit"].as_str().unwrap();
                    json!({"deployed":true,"commit":commit,"seed":format!("seed-{commit}"),"started":[]})
                }
                action::INSTANCE_CREATE if p["instance_name"] == "damaged" => {
                    return Err(orbit_proto::ActionError::coded(
                        "instance.replica_invalid",
                        "snapshot changed",
                    ));
                }
                action::INSTANCE_CREATE => {
                    json!({"container":format!("instance-{}",p["instance_id"]),"address":"10.253.0.32","branch":p["branch"],
                    "commit":"abc1234","conn":{"environment_id":format!("env-{}",p["instance_id"])},"started":[]})
                }
                // A requested commit stands for a same-commit deploy that reports its seed phase.
                action::INSTANCE_DEPLOY if p["commit"].is_string() => {
                    let state = if p["commit"] == RETAKE {
                        "done"
                    } else {
                        "skipped"
                    };
                    let mut out = unchanged(kind, p)?;
                    out["phases"] = json!({"seed": {"state": state, "seconds": 0.1}});
                    out
                }
                action::INSTANCE_DEPLOY => return unchanged(kind, p),
                _ => json!({}),
            })
        });
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

/// The nodes are from before the labels, so the stages on them have their names of then.
async fn fixture(s: &TestState) -> (i64, i64) {
    online_dev(s).await;
    let id = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    idb::set_seed(id, "seed-abc1234", "abc1234", Utc::now())
        .await
        .unwrap();
    let cluster = clusters::insert(
        &clusters::Fields {
            name: "local".into(),
            tld: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    clusters::add_member(cluster, "dev", Utc::now())
        .await
        .unwrap();
    db::node_settings::set_lan_ip("dev", Some("192.168.42.10".parse().unwrap()))
        .await
        .unwrap();
    for (node, host) in [("remote", "10.44.0.7"), ("broken", "10.44.0.8")] {
        db::insert_node(node, host, &["app-dev".into()], Utc::now())
            .await
            .unwrap();
        db::set_role(node, "app-dev", "active", Utc::now())
            .await
            .unwrap();
        db::record_seal_key(node, &s.bus.agent().unwrap().seal_key(node))
            .await
            .unwrap();
        crate::presence::test_seen(node, "0.1.0", Utc::now())
            .await
            .unwrap();
        clusters::add_member(cluster, node, Utc::now())
            .await
            .unwrap();
    }
    db::sql("INSERT INTO replica_node_labels (node, label) SELECT id, name FROM nodes")
        .unwrap()
        .statement()
        .await
        .unwrap();
    (id, cluster)
}

async fn set(s: &TestState, id: i64, node: &str, enabled: bool) -> Value {
    let (st, body) = call(
        s,
        Method::POST,
        &format!("{I}/{id}/replicas"),
        Some(json!({"destination":node,"enabled":enabled})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    body["data"].clone()
}

async fn list(s: &TestState, id: i64) -> Value {
    let (st, body) = call(s, Method::GET, &format!("{I}/{id}/replicas"), None).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    body["data"].clone()
}

async fn done(s: &TestState, op: &Value) -> Value {
    finished(s, op["id"].as_str().unwrap()).await
}

fn assert_replica_timings(result: &Value, nested: bool) {
    assert!(result["seconds"].is_number());
    let phases = result["phases"].as_object().unwrap();
    let mut expected = vec![
        "probe",
        "inspect_before",
        "root_offer",
        "root_pull",
        "root_finish",
        "inspect_after",
        "verify",
        "publish",
    ];
    if nested {
        expected.extend(["inner_offer", "inner_pull", "inner_finish"]);
    }
    assert_eq!(phases.len(), expected.len());
    for name in expected {
        assert_eq!(phases[name]["state"], "done", "{name}");
        assert!(phases[name]["seconds"].is_number(), "{name}");
        assert!(phases[name]["ms"].is_u64(), "{name}");
    }
}

async fn native_fixture(s: &TestState, node: &str) -> (i64, i64, i64) {
    let (primary, _) = fixture(s).await;
    let commit = "a".repeat(40);
    idb::set_seed(primary, &format!("seed-{commit}"), &commit, Utc::now())
        .await
        .unwrap();
    let project = idb::get(primary).await.unwrap().unwrap().project_id;
    let mut settings = db::get_node(node).await.unwrap().unwrap().settings;
    settings.linux_architecture = Some(orbit_proto::role_settings::LinuxArchitecture::Aarch64);
    db::node_settings::set_settings(node, &settings)
        .await
        .unwrap();
    set_task_settings("dev", Some(true), Some(8)).await;
    set_task_settings(node, Some(true), Some(2)).await;
    let (st, body) = create(
        s,
        json!({"project":"shop","node":node,"name":idb::ARM_DEFAULT}),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let made = done(s, &body["data"]).await;
    assert_eq!(made["status"], "succeeded", "{made}");
    let arm = idb::by_name(project, idb::ARM_DEFAULT)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(arm.seed_commit, Some(commit));
    assert_eq!(arm.source_instance_id, None);
    (project, primary, arm.id)
}

#[laravel::test(app=replica_app)]
async fn native_web_default_publishes_to_another_arm_node(app: Application) {
    let s = state(&app).await;
    let (_, _, arm) = native_fixture(&s, "broken").await;
    let mut settings = db::get_node("remote").await.unwrap().unwrap().settings;
    settings.linux_architecture = Some(orbit_proto::role_settings::LinuxArchitecture::Aarch64);
    db::node_settings::set_settings("remote", &settings)
        .await
        .unwrap();
    db::node_settings::set_lan_ip("broken", Some("192.168.42.12".parse().unwrap()))
        .await
        .unwrap();
    let op = set(&s, arm, "remote", true).await;
    let result = done(&s, &op).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(list(&s, arm).await[0]["readiness"], "ready");
    let (st, body) = create(&s, feature("remote")).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let made = done(&s, &body["data"]).await;
    assert_eq!(made["status"], "succeeded", "{made}");
}

#[laravel::test(app=replica_app)]
async fn native_web_default_is_preferred_only_with_room_and_the_same_revision(app: Application) {
    let s = state(&app).await;
    let (project, primary, arm) = native_fixture(&s, "remote").await;
    idb::set_merge_check(primary, Some("Required checks"), Utc::now())
        .await
        .unwrap();
    idb::set_auto_deploy(primary, true, 0, Utc::now())
        .await
        .unwrap();
    let p = db::projects::get_project_by_id(project)
        .await
        .unwrap()
        .unwrap();
    let select = || {
        super::super::linux_task_node(
            &s,
            &p,
            crate::validation::instance::ProjectType::LaravelApp,
            None,
        )
    };
    let (node, seed, _) = select().await.unwrap();
    assert_eq!((node.name.as_str(), seed.id), ("remote", arm));
    let (task, op) = super::super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(project, "native-task"),
    )
    .await
    .unwrap();
    let made = finished(&s, &op.id.to_string()).await;
    assert_eq!(made["status"], "succeeded", "{made}");
    assert_eq!(
        idb::get(task).await.unwrap().unwrap().source_instance_id,
        Some(arm)
    );
    let order = s
        .bus
        .agent()
        .unwrap()
        .runs()
        .into_iter()
        .find(|r| r.kind == action::INSTANCE_CREATE && r.params["instance_id"] == task)
        .unwrap();
    assert_eq!(order.params["source"]["instance_id"], arm);
    assert!(order.params["source"]["replica"].is_null());
    assert!(order.params["base_branch"].is_null());
    assert_eq!(select().await.unwrap().1.id, arm);
    set_task_settings("remote", Some(true), Some(1)).await;
    assert_eq!(select().await.unwrap().1.id, primary);
    set_task_settings("remote", Some(false), Some(2)).await;
    assert_eq!(select().await.unwrap().1.id, primary);
    set_task_settings("remote", Some(true), Some(2)).await;
    s.presence.forget("remote");
    assert_eq!(select().await.unwrap().1.id, primary);
    crate::presence::test_seen("remote", "0.1.0", Utc::now())
        .await
        .unwrap();
    let commit = shared(4);
    idb::set_seed(primary, &format!("seed-{commit}"), &commit, Utc::now())
        .await
        .unwrap();
    assert_eq!(select().await.unwrap().1.id, primary);
    assert_eq!(
        code(&create(&s, feature("remote")).await.1),
        "instance.default_seed_in_flight"
    );
}

#[laravel::test(app=replica_app)]
async fn native_web_default_refresh_is_pinned_and_recovers_on_node_return(app: Application) {
    let s = state(&app).await;
    let (_, primary, arm) = native_fixture(&s, "remote").await;
    let commit = shared(4);
    s.presence.forget("remote");
    idb::set_seed(primary, &format!("seed-{commit}"), &commit, Utc::now())
        .await
        .unwrap();
    refresh_enabled(&s, primary).await.unwrap();
    assert_ne!(
        idb::get(arm).await.unwrap().unwrap().seed_commit.as_ref(),
        Some(&commit)
    );
    crate::presence::test_seen("remote", "0.1.0", Utc::now())
        .await
        .unwrap();
    super::super::replicas::retry(&s, Some("remote"))
        .await
        .unwrap();
    for _ in 0..100 {
        if idb::get(arm).await.unwrap().unwrap().seed_commit.as_ref() == Some(&commit) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        idb::get(arm).await.unwrap().unwrap().seed_commit.as_ref(),
        Some(&commit)
    );
    refresh_enabled(&s, arm).await.unwrap();
    let runs = s.bus.agent().unwrap().runs();
    let deploys: Vec<_> = runs
        .iter()
        .filter(|r| r.kind == action::INSTANCE_DEPLOY)
        .collect();
    assert_eq!(deploys.len(), 1);
    assert_eq!(deploys[0].params["commit"], commit);
    let (_, response) = call(
        &s,
        Method::POST,
        &format!("{I}/{arm}/deploy"),
        Some(json!({"commit":shared(5)})),
    )
    .await;
    assert_eq!(code(&response), "instance.placement_conflict");
}

#[laravel::test(app=replica_app)]
async fn native_web_default_blocks_cross_arch_replication_and_transfers(app: Application) {
    let s = state(&app).await;
    let (_, primary, _) = native_fixture(&s, "remote").await;
    for (path, body, expected) in [
        (
            "replicas",
            json!({"destination":"remote","enabled":true}),
            "instance.replica_ineligible",
        ),
        (
            "transfer",
            json!({"node":"remote"}),
            "instance.placement_conflict",
        ),
    ] {
        let (_, response) = call(
            &s,
            Method::POST,
            &format!("{I}/{primary}/{path}"),
            Some(body),
        )
        .await;
        assert_eq!(code(&response), expected, "{response}");
    }
    assert_eq!(transfers(&s), 0);
}

fn feature(node: &str) -> Value {
    json!({"project":"shop","node":node,"name":"feature"})
}

#[laravel::test(app=replica_app)]
async fn replicas_gate_remote_creates_and_preserve_local_placement(app: Application) {
    let s = state(&app).await;
    let (id, cluster) = fixture(&s).await;
    assert_eq!(
        code(&create(&s, feature("remote")).await.1),
        "instance.default_elsewhere"
    );
    assert_eq!(list(&s, id).await, json!([]));
    let op = set(&s, id, "remote", true).await;
    let result = done(&s, &op).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_replica_timings(&result["result"], false);
    assert_eq!(set(&s, id, "remote", true).await["id"], op["id"]);
    let failed = set(&s, id, "broken", true).await;
    assert_eq!(done(&s, &failed).await["status"], "failed");
    let rows = list(&s, id).await;
    assert_eq!(rows[0]["readiness"], "failed");
    assert_eq!(rows[0]["error_code"], "incus.api_failed");
    assert_eq!(rows[1]["readiness"], "ready");
    assert_eq!(
        code(&create(&s, feature("broken")).await.1),
        "instance.default_elsewhere"
    );
    let (st, body) = create(&s, feature("remote")).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let made = done(&s, &body["data"]).await;
    assert_eq!(made["status"], "succeeded", "{made}");
    let runs = s.bus.agent().unwrap().runs();
    let order = runs
        .iter()
        .find(|r| r.kind == action::INSTANCE_CREATE)
        .unwrap();
    assert_eq!(order.node, "remote");
    assert_eq!(order.params["source"]["instance_id"], id);
    assert_eq!(order.params["source"]["replica"]["generation"], op["id"]);
    assert!(order.params["conn"]["port"].is_number());
    let disable = set(&s, id, "remote", false).await;
    // The admission fences the replica; the Operation only reports it.
    assert_eq!(list(&s, id).await[1]["enabled"], false);
    let disabled = done(&s, &disable).await;
    assert_eq!(disabled["status"], "succeeded");
    let result = &disabled["result"];
    for (key, value) in disabled["input"].as_object().unwrap() {
        assert_eq!(&result[key], value, "{key}: {result}");
    }
    assert_eq!(result["enabled"], false);
    assert!(result["seconds"].is_number(), "{result}");
    let phases = result["phases"].as_object().unwrap();
    assert_eq!(phases.len(), 1, "{result}");
    assert_eq!(phases["disable"]["state"], "done");
    assert!(phases["disable"]["seconds"].is_number(), "{result}");
    assert!(phases["disable"]["ms"].is_u64(), "{result}");
    assert_eq!(
        create(&s, feature("remote")).await.1["data"]["id"],
        body["data"]["id"]
    );
    let mut other = feature("remote");
    other["name"] = json!("other");
    assert_eq!(
        code(&create(&s, other.clone()).await.1),
        "instance.default_elsewhere"
    );
    other["node"] = json!("dev");
    let (_, local) = create(&s, other).await;
    assert_eq!(done(&s, &local["data"]).await["status"], "succeeded");
    let runs = s.bus.agent().unwrap().runs();
    let creates: Vec<_> = runs
        .iter()
        .filter(|r| r.kind == action::INSTANCE_CREATE)
        .collect();
    assert_eq!(creates.len(), 2);
    assert!(creates[1].params["source"].get("replica").is_none());
    clusters::remove_member(cluster, "remote", Utc::now())
        .await
        .unwrap();
    let elsewhere = clusters::insert(
        &clusters::Fields {
            name: "elsewhere".into(),
            tld: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    clusters::add_member(elsewhere, "remote", Utc::now())
        .await
        .unwrap();
    let (_, refused) = call(
        &s,
        Method::POST,
        &format!("{I}/{id}/replicas"),
        Some(json!({"destination":"remote","enabled":true})),
    )
    .await;
    assert_eq!(code(&refused), "instance.replica_ineligible");
}

#[laravel::test(app = replica_app)]
async fn replica_list_refuses_unknown_instances_and_creates_no_destinations(app: Application) {
    let s = state(&app).await;
    let (id, _) = fixture(&s).await;
    let before = idb::list(&idb::Filter::default(), 50).await.unwrap();
    let operations = operation_count().await;
    assert_eq!(list(&s, id).await, json!([]));
    assert_eq!(operation_count().await, operations);
    let (status, body) = call(&s, Method::GET, &format!("{I}/999999/replicas"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(code(&body), "not_found");
    assert_eq!(operation_count().await, operations);
    assert!(db::replicas::list(id, None).await.unwrap().is_empty());
    assert_eq!(
        idb::list(&idb::Filter::default(), 50).await.unwrap(),
        before
    );
    assert!(s.bus.agent().unwrap().runs().is_empty());
}

#[laravel::test(app = replica_app)]
async fn replica_set_refuses_local_production_and_unknown_destinations(app: Application) {
    let s = state(&app).await;
    let (id, cluster) = fixture(&s).await;
    db::insert_node("prod", "10.44.0.9", &["app-prod".into()], Utc::now())
        .await
        .unwrap();
    db::set_role("prod", "app-prod", "active", Utc::now())
        .await
        .unwrap();
    clusters::add_member(cluster, "prod", Utc::now())
        .await
        .unwrap();
    let before = idb::list(&idb::Filter::default(), 50).await.unwrap();
    let operations = operation_count().await;
    for (destination, status, expected) in [
        ("dev", StatusCode::CONFLICT, "instance.replica_ineligible"),
        ("prod", StatusCode::CONFLICT, "instance.replica_ineligible"),
        (
            "unknown",
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        ),
    ] {
        let (got, body) = call(
            &s,
            Method::POST,
            &format!("{I}/{id}/replicas"),
            Some(json!({"destination":destination,"enabled":true})),
        )
        .await;
        assert_eq!(got, status, "{destination}: {body}");
        assert_eq!(code(&body), expected, "{destination}");
        assert!(db::replicas::list(id, None).await.unwrap().is_empty());
        assert_eq!(
            idb::list(&idb::Filter::default(), 50).await.unwrap(),
            before
        );
        assert_eq!(operation_count().await, operations);
        assert!(s.bus.agent().unwrap().runs().is_empty());
    }
}

/// Release one receipt and keep the next step (possibly the next generation) held.
async fn advance(s: &TestState) {
    let agent = s.bus.agent().unwrap();
    assert!(s.bus.release_order(&agent.runs().last().unwrap().order));
    agent.wait_for_held_receipt().await;
}

async fn held_transfer(s: &TestState, nth: usize) -> (i64, Value) {
    let (id, _) = fixture(s).await;
    let agent = s.bus.agent().unwrap();
    agent.hold_nth_kind(action::INSTANCE_REPLICA, nth);
    let op = set(s, id, "remote", true).await;
    agent.wait_for_held_receipt().await;
    (id, op)
}

// The test app has no cleanup worker. Each replica commit signals this Notify.
async fn replica_committed(s: &TestState) {
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        s.replica_cleanup.notified(),
    )
    .await
    .unwrap();
}

async fn assert_follow_up(s: &TestState, id: i64, old: &Value, commit: &str, count: i64) {
    let agent = s.bus.agent().unwrap();
    let runs = agent.runs();
    let probe = &runs.last().unwrap().params;
    assert_eq!(probe["action"]["step"], "probe");
    assert_eq!(probe["plan"]["snapshot"], format!("seed-{commit}"));
    let next = row(s, id, "remote").await;
    assert_ne!(next["operation_id"], old["id"]);
    assert_eq!(next["operation_id"], probe["plan"]["generation"]);
    assert_eq!(next["intended_version"], commit);
    assert_eq!(operation_count().await, count);
    replica_committed(s).await;
    let failed = done(s, old).await;
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["error_code"], "instance.replica_stale");
    assert_eq!(
        code(&create(s, feature("remote")).await.1),
        "instance.default_elsewhere"
    );
    s.bus.release_held();
    replica_committed(s).await;
    let result = finished(s, next["operation_id"].as_str().unwrap()).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert_eq!(operation_count().await, count);
}

#[laravel::test(app=replica_app)]
async fn replica_coalesces_deployments_and_manual_enable_through_finish(app: Application) {
    let s = state(&app).await;
    let (id, op) = held_transfer(&s, 4).await;
    let initial = db::replicas::revision(id).await.unwrap();
    for commit in ["abc1234", "def5678"] {
        idb::set_seed(id, &format!("seed-{commit}"), commit, Utc::now())
            .await
            .unwrap();
        refresh_enabled(&s, id).await.unwrap();
        assert_eq!(set(&s, id, "remote", true).await["id"], op["id"]);
        let selected = db::replicas::list(id, None).await.unwrap().pop().unwrap();
        assert_eq!(json!(selected.operation), op["id"]);
        assert_eq!(selected.revision, initial);
        assert_eq!(operation_count().await, 1);
    }
    advance(&s).await;
    assert_eq!(
        s.bus.agent().unwrap().runs().last().unwrap().params["action"]["step"],
        "finish"
    );
    advance(&s).await; // No second inspect or verify for the stale transfer.
    assert_follow_up(&s, id, &op, "def5678", 2).await;
}

#[laravel::test(app=replica_app)]
async fn replica_completion_cannot_publish_across_a_same_commit_retake(app: Application) {
    let s = state(&app).await;
    let (id, op) = held_transfer(&s, 7).await;
    idb::set_seed(id, "seed-abc1234", "abc1234", Utc::now())
        .await
        .unwrap();
    refresh_enabled(&s, id).await.unwrap();
    assert_eq!(row(&s, id, "remote").await["operation_id"], op["id"]);
    advance(&s).await;
    assert_follow_up(&s, id, &op, "abc1234", 2).await;
}

#[laravel::test(app=replica_app)]
async fn replica_disable_immediately_fences_a_verification(app: Application) {
    let s = state(&app).await;
    let (id, op) = held_transfer(&s, 7).await;
    let disabled = set(&s, id, "remote", false).await;
    replica_committed(&s).await;
    assert_eq!(row(&s, id, "remote").await["readiness"], "disabled");
    s.bus.release_held();
    replica_committed(&s).await;
    assert_eq!(
        done(&s, &op).await["error_code"],
        "instance.replica_ineligible"
    );
    refresh_enabled(&s, id).await.unwrap();
    assert_eq!(row(&s, id, "remote").await["operation_id"], disabled["id"]);
    assert_eq!(operation_count().await, 2);
}

#[laravel::test(app=replica_app)]
async fn replica_reenable_waits_for_the_fenced_transfer_even_on_the_same_seed(app: Application) {
    let s = state(&app).await;
    let (id, op) = held_transfer(&s, 7).await;
    let disabled = set(&s, id, "remote", false).await;
    replica_committed(&s).await;
    assert_eq!(done(&s, &disabled).await["status"], "succeeded");
    assert_eq!(set(&s, id, "remote", true).await["id"], op["id"]);
    let pending = row(&s, id, "remote").await;
    assert_eq!(pending["readiness"], "refreshing");
    assert_eq!(pending["operation_id"], op["id"]);
    crate::api::instances::replicas::retry(&s, None)
        .await
        .unwrap();
    refresh_enabled(&s, id).await.unwrap();
    assert_eq!(operation_count().await, 2);
    advance(&s).await;
    assert_follow_up(&s, id, &op, "abc1234", 3).await;
}

#[laravel::test(app=replica_app)]
async fn replica_failure_on_the_current_revision_waits_for_a_retry_signal(app: Application) {
    let s = state(&app).await;
    let (id, cluster) = fixture(&s).await;
    let failed = ended_refresh(id, "remote", cluster, "node.offline").await;
    refresh_enabled(&s, id).await.unwrap();
    assert_eq!(row(&s, id, "remote").await["operation_id"], failed);
    assert_eq!(operation_count().await, 1);
}

#[laravel::test(app=replica_app)]
async fn replica_waits_for_deploy_to_release_its_committed_seed(app: Application) {
    let s = state(&app).await;
    let (id, op) = held_transfer(&s, 7).await;
    let i = idb::get(id).await.unwrap().unwrap();
    let mut deploy = crate::operations::instances::record_deploy(&i, None, "manual")
        .await
        .unwrap();
    idb::set_seed(id, "seed-def5678", "def5678", Utc::now())
        .await
        .unwrap();
    let agent = s.bus.agent().unwrap();
    assert!(s.bus.release_order(&agent.runs().last().unwrap().order));
    replica_committed(&s).await;
    refresh_enabled(&s, id).await.unwrap();
    assert_eq!(operation_count().await, 2);
    // A later deployment step can fail after the new seed committed.
    deploy.status = db::Status::Failed;
    deploy.finished_at = Some(Utc::now());
    db::finish_operation(&deploy).await.unwrap();
    agent.wait_for_held_receipt().await;
    assert_eq!(done(&s, &op).await["error_code"], "instance.replica_stale");
    assert_eq!(row(&s, id, "remote").await["intended_version"], "def5678");
    s.bus.release_held();
    replica_committed(&s).await;
    assert_eq!(row(&s, id, "remote").await["readiness"], "ready");
    assert_eq!(operation_count().await, 3);
}

#[laravel::test(app=replica_app)]
async fn replica_deployment_refresh_is_independent_of_each_destination(app: Application) {
    let s = state(&app).await;
    let (id, _) = fixture(&s).await;
    for node in ["broken", "remote"] {
        done(&s, &set(&s, id, node, true).await).await;
    }
    let old = list(&s, id).await;
    let revision = db::replicas::revision(id).await.unwrap();
    let agent = s.bus.agent().unwrap();
    agent.hold_kind(action::INSTANCE_REPLICA);
    // A same-commit retake keeps the snapshot name and still needs a new revision.
    let deployed = redeploy(&s, id, Some(RETAKE)).await;
    assert_eq!(deployed["result"]["deployed"], false);
    assert_eq!(deployed["result"]["seed"], "seed-abc1234");
    assert_eq!(db::replicas::revision(id).await.unwrap(), revision + 1);
    // Both destinations can start before either returns its first receipt.
    while agent.pending_count() < 2 {
        agent.wait_for_held_receipt().await;
    }
    s.bus.release_held();
    let rows = list(&s, id).await;
    for n in 0..2 {
        assert_ne!(old[n]["operation_id"], rows[n]["operation_id"]);
        finished(&s, rows[n]["operation_id"].as_str().unwrap()).await;
    }
    let rows = list(&s, id).await;
    assert_eq!(rows[0]["readiness"], "failed");
    assert_eq!(rows[1]["readiness"], "ready");
    assert_eq!(rows[1]["verified_version"], "abc1234");
}

/// Deploys the default with an optional requested commit and answers its finished Operation.
async fn redeploy(s: &TestState, id: i64, commit: Option<&str>) -> Value {
    let body = commit.map(|c| json!({"commit": c}));
    let (st, body) = call(s, Method::POST, &format!("{I}/{id}/deploy"), body).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let deployed = done(s, &body["data"]).await;
    assert_eq!(deployed["status"], "succeeded", "{deployed}");
    deployed
}

/// Started replica transfers: each one probes first.
fn transfers(s: &TestState) -> usize {
    let agent = s.bus.agent().unwrap();
    agent
        .runs()
        .iter()
        .filter(|r| r.kind == action::INSTANCE_REPLICA && r.params["action"]["step"] == "probe")
        .count()
}

#[laravel::test(app=replica_app)]
async fn replica_same_commit_noop_deploy_keeps_the_seed_revision_and_starts_no_transfer(
    app: Application,
) {
    let s = state(&app).await;
    let (id, _) = fixture(&s).await;
    for node in ["broken", "remote"] {
        done(&s, &set(&s, id, node, true).await).await;
    }
    let revision = db::replicas::revision(id).await.unwrap();
    let old = list(&s, id).await;
    let (started, operations) = (transfers(&s), operation_count().await);
    let deployed = redeploy(&s, id, None).await;
    assert_eq!(deployed["result"]["deployed"], false);
    assert!(deployed["result"]["phases"]["seed"].is_null());
    // The completion hook spawns its own refresh. This one ends before the assertions.
    refresh_enabled(&s, id).await.unwrap();
    assert_eq!(db::replicas::revision(id).await.unwrap(), revision);
    let rows = list(&s, id).await;
    for n in 0..2 {
        assert_eq!(rows[n]["operation_id"], old[n]["operation_id"]);
    }
    assert_eq!(operation_count().await, operations + 1); // Only the deploy.
    assert_eq!(transfers(&s), started);
}

#[laravel::test(app=replica_app)]
async fn a_deploy_without_a_seed_phase_backfills_missing_or_different_seed_metadata(
    app: Application,
) {
    let s = state(&app).await;
    online_dev(&s).await;
    let id = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    let stored = [
        None,
        Some(("seed-def5678", "abc1234")),
        Some(("seed-abc1234", "def5678")),
    ];
    for (n, stored) in stored.into_iter().enumerate() {
        if let Some((snapshot, commit)) = stored {
            idb::set_seed(id, snapshot, commit, Utc::now())
                .await
                .unwrap();
        }
        let revision = db::replicas::revision(id).await.unwrap();
        // The agent's answer names no seed phase, or a skipped one.
        let commit = (n % 2 == 1).then_some(SKIP_SEED);
        let deployed = redeploy(&s, id, commit).await;
        assert_eq!(deployed["result"]["deployed"], false, "{stored:?}");
        let i = idb::get(id).await.unwrap().unwrap();
        assert_eq!(
            i.seed_snapshot.as_deref(),
            Some("seed-abc1234"),
            "{stored:?}"
        );
        assert_eq!(i.seed_commit.as_deref(), Some("abc1234"), "{stored:?}");
        assert_eq!(
            db::replicas::revision(id).await.unwrap(),
            revision + 1,
            "{stored:?}"
        );
    }
    // Once the stored seed matches, neither answer moves the revision.
    let revision = db::replicas::revision(id).await.unwrap();
    for commit in [None, Some(SKIP_SEED)] {
        redeploy(&s, id, commit).await;
        assert_eq!(
            db::replicas::revision(id).await.unwrap(),
            revision,
            "{commit:?}"
        );
    }
}

#[laravel::test(app=replica_app)]
async fn replica_nested_pair_requires_convergence_and_both_verifications(app: Application) {
    let s = state(&app).await;
    let (id, _) = fixture(&s).await;
    let project = idb::get(id).await.unwrap().unwrap().project_id;
    let fleet = serde_json::from_value(json!({
        "api":"http://10.42.1.1:8080","nodes":["app-dev"],"memory":"32GiB"
    }))
    .unwrap();
    db::nested_fleets::set(project, Some(&fleet)).await.unwrap();
    db::nested_fleets::mark(id, false).await.unwrap();
    let path = format!("{I}/{id}/replicas");
    let (_, body) = call(
        &s,
        Method::POST,
        &path,
        Some(json!({"destination":"remote","enabled":true})),
    )
    .await;
    assert_eq!(code(&body), "instance.nested_fleet_unavailable");
    let previous = orbit_proto::RoleSettings {
        nested_fleet: Some(true),
        ..Default::default()
    };
    let settings = orbit_proto::RoleSettings {
        nested_memory_cap_gib: Some(10),
        ..previous.clone()
    };
    for node in ["remote", "broken"] {
        db::node_settings::set_settings(node, &settings)
            .await
            .unwrap();
        s.node_states
            .record(applied_report(node, &previous, true), Utc::now());
        let (_, body) = call(
            &s,
            Method::POST,
            &format!("{I}/{id}/replicas"),
            Some(json!({"destination":node,"enabled":true})),
        )
        .await;
        assert_eq!(code(&body), "instance.nested_fleet_unavailable");
        s.node_states
            .record(applied_report(node, &settings, true), Utc::now());
        let op = set(&s, id, node, true).await;
        let result = done(&s, &op).await;
        assert_eq!(
            result["status"],
            if node == "remote" {
                "succeeded"
            } else {
                "failed"
            },
            "{result}"
        );
        if node == "remote" {
            assert_replica_timings(&result["result"], true);
        }
    }
    let rows = list(&s, id).await;
    assert_eq!(rows[0]["readiness"], "failed");
    assert!(rows[0]["verified_version"].is_null());
    let mut overridden = feature("remote");
    overridden["nested_memory_cap_gib"] = json!(32);
    assert_eq!(code(&create(&s, overridden).await.1), "validation.failed");
    let (_, body) = call(
        &s,
        Method::POST,
        &path,
        Some(json!({
            "destination":"remote","enabled":true,"nested_memory_cap_gib":32
        })),
    )
    .await;
    assert_eq!(code(&body), "validation.failed");
    let (_, body) = create(&s, feature("remote")).await;
    let result = done(&s, &body["data"]).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    let runs = s.bus.agent().unwrap().runs();
    let parts: Vec<_> = runs
        .iter()
        .filter(|r| r.node == "remote")
        .filter_map(|r| match r.params["action"]["step"].as_str()? {
            "pull" => r.params["action"]["part"].as_str(),
            "pull_inner_refresh" => {
                assert_eq!(r.params["action"]["offer"]["inner_transfer"], "zfs_refresh");
                Some("inner")
            }
            _ => None,
        })
        .collect();
    assert_eq!(parts, ["container", "inner"]);
    let order = runs
        .iter()
        .find(|r| r.kind == action::INSTANCE_CREATE)
        .unwrap();
    let nested: orbit_proto::nested_fleet::NestedFleet =
        serde_json::from_value(order.params["nested"].clone()).unwrap();
    assert_eq!(nested, fleet);
    assert_eq!(
        order.params["source"]["replica"]["identity"]["inner"],
        "a".repeat(64)
    );
}

#[laravel::test(app=replica_app)]
async fn replica_damaged_at_create_is_fenced_until_retry(app: Application) {
    let s = state(&app).await;
    let (id, _) = fixture(&s).await;
    let op = set(&s, id, "remote", true).await;
    assert_eq!(done(&s, &op).await["status"], "succeeded");
    let mut request = feature("remote");
    request["name"] = json!("damaged");
    let (_, body) = create(&s, request).await;
    assert_eq!(done(&s, &body["data"]).await["status"], "failed");
    let rows = list(&s, id).await;
    assert_eq!(rows[0]["readiness"], "failed");
    assert_eq!(rows[0]["error_code"], "instance.replica_invalid");
    assert_eq!(
        code(&create(&s, feature("remote")).await.1),
        "instance.default_elsewhere"
    );
    let retry = set(&s, id, "remote", true).await;
    assert_ne!(retry["id"], op["id"]);
    assert_eq!(done(&s, &retry).await["status"], "succeeded");
    assert_eq!(list(&s, id).await[0]["readiness"], "ready");
}

#[laravel::test(app=replica_app)]
async fn replica_cleanup_retries_retired_generations_and_preserves_held_and_current_copies(
    app: Application,
) {
    use crate::{
        db::replicas,
        operations::{
            kinds::instances::{CREATE, seed_key},
            replicas::cleanup,
        },
    };
    let s = state(&app).await;
    let (id, _) = fixture(&s).await;
    let agent = s.bus.agent().unwrap();
    let mut ids = Vec::new();
    for commit in ["1111111", "abc1234", "abc1234"] {
        idb::set_seed(id, &format!("seed-{commit}"), commit, Utc::now())
            .await
            .unwrap();
        let op = set(&s, id, "remote", true).await;
        assert_eq!(done(&s, &op).await["status"], "succeeded");
        ids.push(op["id"].clone());
    }
    let hold = uuid::Uuid::new_v4();
    s.locks.hold(hold, CREATE, &[seed_key(id)]);
    assert!(!cleanup(&s).await.unwrap());
    let pending = replicas::pending().await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].plan.generation.to_string(), ids[0]);
    assert!(pending[0].identity.is_some());
    assert!(!pending[0].staging);
    s.locks.release(hold);
    // The first retire reports a busy volume. Its identity must survive that receipt.
    assert!(cleanup(&s).await.unwrap());
    assert_eq!(
        replicas::pending().await.unwrap()[0]
            .plan
            .generation
            .to_string(),
        ids[0]
    );
    // Loss of the destination must not forget the retired generation, even after
    // another refresh overwrites the previous pointer.
    s.presence.forget("remote");
    assert!(cleanup(&s).await.unwrap());
    crate::presence::test_seen("remote", "0.1.0", Utc::now())
        .await
        .unwrap();
    idb::set_seed(id, "seed-abc1234", "abc1234", Utc::now())
        .await
        .unwrap();
    let op = set(&s, id, "remote", true).await;
    assert_eq!(done(&s, &op).await["status"], "succeeded");
    assert!(!cleanup(&s).await.unwrap());
    assert!(replicas::pending().await.unwrap().is_empty());
    let retired: Vec<_> = agent
        .runs()
        .into_iter()
        .filter(|r| r.params["action"]["staging"] == false)
        .map(|r| r.params["plan"]["generation"].clone())
        .collect();
    assert_eq!(retired.len(), 3);
    assert_eq!(retired.iter().filter(|id| **id == ids[0]).count(), 2);
    assert!(retired.contains(&ids[1]));
    assert_eq!(list(&s, id).await[0]["readiness"], "ready");
    done(&s, &set(&s, id, "remote", false).await).await;
    assert_eq!(replicas::pending().await.unwrap().len(), 2);
    assert!(!cleanup(&s).await.unwrap());
    assert!(replicas::pending().await.unwrap().is_empty());
    let count = agent.runs().len();
    assert!(!cleanup(&s).await.unwrap());
    assert_eq!(agent.runs().len(), count);
}

#[laravel::test(app=replica_app)]
async fn replica_cleanup_serializes_each_node_and_generation_only(app: Application) {
    use crate::{db::replicas, operations::replicas::cleanup};
    let s = state(&app).await;
    let (id, _, first) = nested_fixture(&s).await;
    idb::set_seed(id, "seed-0000006", "0000006", Utc::now())
        .await
        .unwrap();
    let second = set(&s, id, "remote", true).await;
    assert_eq!(done(&s, &second).await["status"], "succeeded");
    done(&s, &set(&s, id, "remote", false).await).await;
    // Two generations on both nodes, plus two inner stages and one root stage.
    assert_eq!(replicas::pending().await.unwrap().len(), 7);
    let agent = s.bus.agent().unwrap();
    let start = agent.runs().len();
    agent.hold_kind(action::INSTANCE_REPLICA);
    let inspect = async {
        while agent.pending_count() < 4 {
            agent.wait_for_held_receipt().await;
        }
        let runs = agent.runs();
        let held = &runs[start..];
        assert_eq!(held.len(), 4);
        for generation in [&first, &second["id"]] {
            for node in ["dev", "remote"] {
                assert!(held.iter().any(|r| r.node == node
                    && r.params["plan"]["generation"] == *generation
                    && r.params["action"]["step"] == "cleanup"));
            }
        }
        s.bus.release_held();
    };
    let (retry, ()) = tokio::join!(cleanup(&s), inspect);
    assert!(!retry.unwrap());
    assert_eq!(agent.runs().len() - start, 7);
    assert!(replicas::pending().await.unwrap().is_empty());
}

#[laravel::test(app=replica_app)]
async fn replica_cleanup_drains_in_flight_stage_removal_after_a_database_error(app: Application) {
    use crate::{
        db::replicas,
        locks::{Key, ResourceKind},
        operations::replicas::cleanup,
    };
    let s = state(&app).await;
    let (id, _) = fixture(&s).await;
    idb::set_seed(id, "seed-0000005", "0000005", Utc::now())
        .await
        .unwrap();
    let op = set(&s, id, "remote", true).await;
    assert_eq!(done(&s, &op).await["status"], "succeeded");
    let mut other = replicas::pending().await.unwrap().pop().unwrap().plan;
    assert!(!cleanup(&s).await.unwrap()); // Clear the source's temporary copy.
    done(&s, &set(&s, id, "remote", false).await).await;

    // One group has a generation followed by its root stage. Another has just a root stage.
    other.instance_id += 1;
    other.generation = uuid::Uuid::new_v4();
    replicas::track_stage(&other, Stage::Root).await.unwrap();
    db::sql(
        "CREATE TRIGGER refuse_generation_ack BEFORE DELETE ON instance_replica_resources
             WHEN OLD.generation = json_extract(OLD.plan, '$.generation')
             BEGIN SELECT RAISE(ABORT, 'generation acknowledgement failed'); END",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();

    let agent = s.bus.agent().unwrap();
    let start = agent.runs().len();
    agent.hold_kind(action::INSTANCE_REPLICA);
    let mut drain = std::pin::pin!(cleanup(&s));
    let inspect = async {
        while agent.pending_count() < 2 {
            agent.wait_for_held_receipt().await;
        }
        let runs = agent.runs();
        let held = &runs[start..];
        let generation = held
            .iter()
            .find(|r| r.params["action"]["step"] == "cleanup")
            .unwrap();
        let stage = held
            .iter()
            .find(|r| r.params["action"]["step"] == "remove_root_stage")
            .unwrap();
        assert!(s.bus.release_order(&generation.order));
        // The next order in the failed group proves SQLite has rejected its acknowledgement.
        while agent.pending_count() < 2 {
            agent.wait_for_held_receipt().await;
        }
        let key = Key::new(
            ResourceKind::Extension("replica-stage"),
            format!("{}:remote", other.instance_id),
        );
        assert!(s.locks.has_claim(&key));
        let (node, receipt) = agent.take_pending(&stage.order).unwrap();
        assert!(s.bus.deliver_receipt(&node, receipt));
        s.bus.release_held();
    };
    tokio::select! {
        result = &mut drain => panic!("cleanup returned with a stage removal in flight: {result:?}"),
        () = inspect => {}
    }
    assert!(drain.await.unwrap());
    let left = replicas::pending().await.unwrap();
    assert_eq!(left.len(), 1);
    assert!(left[0].stage.is_none());
    db::sql("DROP TRIGGER refuse_generation_ack")
        .unwrap()
        .statement()
        .await
        .unwrap();
    assert!(!cleanup(&s).await.unwrap());
    assert!(replicas::pending().await.unwrap().is_empty());
}

#[laravel::test(app=replica_app)]
async fn replica_recovery_after_interruption_and_source_removal_is_generation_scoped(
    app: Application,
) {
    use crate::{db::replicas, operations::replicas::cleanup};
    let s = state(&app).await;
    let (id, _) = fixture(&s).await;
    let other = instance_on("dev", "other", "generic", status::ACTIVE).await;
    idb::set_seed(other, "seed-abc1234", "abc1234", Utc::now())
        .await
        .unwrap();
    let op = set(&s, other, "remote", true).await;
    assert_eq!(done(&s, &op).await["status"], "succeeded");
    let op = set(&s, id, "remote", true).await;
    assert_eq!(done(&s, &op).await["status"], "succeeded");
    let mut plan = replicas::pending()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.plan.instance_id == id as u64)
        .unwrap()
        .plan;
    assert!(!cleanup(&s).await.unwrap());
    // Simulate process loss after staging but before receipt. Recovery sees an open
    // operation until Hub startup marks it interrupted.
    let mut interrupted = crate::operations::record(
        "remote",
        action::INSTANCE_REPLICA,
        json!({"source_instance_id":id}),
    )
    .await
    .unwrap();
    plan.generation = interrupted.id;
    replicas::track(&plan).await.unwrap();
    assert!(replicas::pending().await.unwrap().is_empty());
    interrupted.status = db::Status::Failed;
    interrupted.finished_at = Some(Utc::now());
    db::finish_operation(&interrupted).await.unwrap();
    assert_eq!(replicas::pending().await.unwrap().len(), 2);
    s.presence.forget("dev");
    assert!(cleanup(&s).await.unwrap());
    let pending = replicas::pending().await.unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].staging);
    assert_eq!(pending[0].plan.generation, plan.generation);
    idb::delete(id).await.unwrap();
    crate::presence::test_seen("dev", "0.1.0", Utc::now())
        .await
        .unwrap();
    let pending = replicas::pending().await.unwrap();
    assert_eq!(pending.len(), 2);
    assert!(pending.iter().all(|r| r.plan.instance_id == id as u64));
    assert!(!cleanup(&s).await.unwrap());
    assert!(replicas::pending().await.unwrap().is_empty());
    assert_eq!(list(&s, other).await[0]["readiness"], "ready");
}

/// The replica row on `node`.
async fn row(s: &TestState, id: i64, node: &str) -> Value {
    list(s, id)
        .await
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["destination"] == node)
        .cloned()
        .unwrap()
}

/// The replica row on `node` once a refresh other than Operation `before` started and finished.
async fn refreshed(s: &TestState, id: i64, node: &str, before: &Value) -> Value {
    for _ in 0..500 {
        let r = row(s, id, node).await;
        if r["operation_id"] != *before {
            finished(s, r["operation_id"].as_str().unwrap()).await;
            return row(s, id, node).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("no new refresh of the replica on {node}");
}

/// Records a refresh of the replica on `node` the way an older Hub did, ended with `code` as a restart leaves it.
async fn ended_refresh(id: i64, node: &str, cluster: i64, code: &str) -> Value {
    let i = idb::get(id).await.unwrap().unwrap();
    let mut op = crate::operations::record(
        node,
        action::INSTANCE_REPLICA,
        json!({"source_instance_id":id,"source":i.node,"destination":node,"enabled":true,
            "intended_version":i.seed_commit}),
    )
    .await
    .unwrap();
    db::replicas::enable(&i, node, cluster, op.id)
        .await
        .unwrap();
    op.status = db::Status::Failed;
    op.error_code = Some(code.into());
    op.error = Some("ended".into());
    op.finished_at = Some(Utc::now());
    db::finish_operation(&op).await.unwrap();
    json!(op.id)
}

#[laravel::test(app=replica_app)]
async fn replica_refresh_interrupted_by_a_restart_runs_again_at_hub_start(app: Application) {
    use crate::api::instances::replicas::retry;
    let s = state(&app).await;
    let (id, cluster) = fixture(&s).await;
    assert_eq!(
        done(&s, &set(&s, id, "remote", true).await).await["status"],
        "succeeded"
    );
    done(&s, &set(&s, id, "broken", true).await).await;
    let disabled = set(&s, id, "broken", false).await;
    // The default deployed, its refresh started and the Hub restarted under it.
    idb::set_seed(id, "seed-def5678", "def5678", Utc::now())
        .await
        .unwrap();
    let before = ended_refresh(id, "remote", cluster, "operation.interrupted").await;
    let stale = row(&s, id, "remote").await;
    assert_eq!(stale["readiness"], "failed");
    assert_eq!(stale["verified_version"], "abc1234");
    retry(&s, None).await.unwrap();
    let ready = refreshed(&s, id, "remote", &before).await;
    assert_eq!(ready["readiness"], "ready", "{ready}");
    assert_eq!(ready["verified_version"], "def5678");
    // A ready replica and a disabled one are left alone.
    retry(&s, None).await.unwrap();
    assert_eq!(
        row(&s, id, "remote").await["operation_id"],
        ready["operation_id"]
    );
    assert_eq!(row(&s, id, "broken").await["operation_id"], disabled["id"]);
}

#[laravel::test(app=replica_app)]
async fn replica_refresh_failed_on_an_unready_node_runs_again_when_it_is_ready(app: Application) {
    let s = state(&app).await;
    let (id, _) = fixture(&s).await;
    let project = idb::get(id).await.unwrap().unwrap().project_id;
    let fleet = serde_json::from_value(json!({
        "api":"http://10.42.1.1:8080","nodes":["app-dev"],"memory":"32GiB"
    }))
    .unwrap();
    db::nested_fleets::set(project, Some(&fleet)).await.unwrap();
    db::nested_fleets::mark(id, false).await.unwrap();
    let settings = orbit_proto::RoleSettings {
        nested_fleet: Some(true),
        ..Default::default()
    };
    db::node_settings::set_settings("remote", &settings)
        .await
        .unwrap();
    s.node_states
        .record(applied_report("remote", &settings, true), Utc::now());
    let first = set(&s, id, "remote", true).await;
    assert_eq!(done(&s, &first).await["status"], "succeeded");
    // The Hub asks before the node reported its settings applied again.
    s.node_states
        .record(applied_report("remote", &settings, false), Utc::now());
    idb::set_seed(id, "seed-def5678", "def5678", Utc::now())
        .await
        .unwrap();
    crate::api::instances::replicas::refresh((*s).clone(), id);
    let failed = refreshed(&s, id, "remote", &first["id"]).await;
    assert_eq!(failed["readiness"], "failed", "{failed}");
    assert_eq!(failed["error_code"], "instance.nested_fleet_unavailable");
    assert_eq!(failed["verified_version"], "abc1234");
    // Hub start and a report that still shows nothing applied leave it waiting.
    crate::api::instances::replicas::retry(&s, None)
        .await
        .unwrap();
    crate::presence::test_report(&s, applied_report("remote", &settings, false), Utc::now())
        .await
        .unwrap();
    assert_eq!(
        row(&s, id, "remote").await["operation_id"],
        failed["operation_id"]
    );
    crate::presence::test_report(&s, applied_report("remote", &settings, true), Utc::now())
        .await
        .unwrap();
    let ready = refreshed(&s, id, "remote", &failed["operation_id"]).await;
    assert_eq!(ready["readiness"], "ready", "{ready}");
    assert_eq!(ready["verified_version"], "def5678");
    let op = db::get_operation(ready["operation_id"].as_str().unwrap().parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(op.input["retry"], "node");

    // An offline destination fails its refresh, and its return runs it again.
    s.presence.forget("remote");
    idb::set_seed(id, "seed-0a0a0a0", "0a0a0a0", Utc::now())
        .await
        .unwrap();
    crate::api::instances::replicas::refresh((*s).clone(), id);
    let offline = refreshed(&s, id, "remote", &ready["operation_id"]).await;
    assert_eq!(offline["error_code"], "node.offline", "{offline}");
    assert!(
        crate::presence::test_come_online(&s, "remote", Utc::now())
            .await
            .unwrap()
    );
    let ready = refreshed(&s, id, "remote", &offline["operation_id"]).await;
    assert_eq!(ready["readiness"], "ready", "{ready}");
    assert_eq!(ready["verified_version"], "0a0a0a0");
}

#[laravel::test(app=replica_app)]
async fn replica_refresh_retries_only_the_current_seed_and_other_failures_at_start(
    app: Application,
) {
    use crate::api::instances::replicas::retry;
    let s = state(&app).await;
    let (id, cluster) = fixture(&s).await;
    // A row an older Hub left: its refresh of abc1234 waited on the node, then the default deployed again.
    let old = ended_refresh(id, "remote", cluster, "instance.nested_fleet_unavailable").await;
    idb::set_seed(id, "seed-def5678", "def5678", Utc::now())
        .await
        .unwrap();
    let agent = s.bus.agent().unwrap();
    agent.hold_kind(action::INSTANCE_REPLICA);
    retry(&s, Some("remote")).await.unwrap();
    let running = row(&s, id, "remote").await;
    assert_ne!(running["operation_id"], old);
    assert_eq!(running["intended_version"], "def5678");
    assert_eq!(running["readiness"], "refreshing");
    // One refresh per replica: nothing starts while it runs.
    retry(&s, None).await.unwrap();
    retry(&s, Some("remote")).await.unwrap();
    assert_eq!(
        row(&s, id, "remote").await["operation_id"],
        running["operation_id"]
    );
    agent.wait_for_held_receipt().await;
    s.bus.release_held();
    let ready = refreshed(&s, id, "remote", &old).await;
    assert_eq!(ready["verified_version"], "def5678", "{ready}");
    let snapshots: Vec<_> = agent
        .runs()
        .iter()
        .filter(|r| r.kind == action::INSTANCE_REPLICA)
        .map(|r| r.params["plan"]["snapshot"].clone())
        .collect();
    assert!(
        snapshots.iter().all(|s| s == "seed-def5678"),
        "{snapshots:?}"
    );

    // A refresh that failed for another reason waits for a deployment or the next Hub start.
    let failed = set(&s, id, "broken", true).await;
    assert_eq!(done(&s, &failed).await["status"], "failed");
    retry(&s, Some("broken")).await.unwrap();
    assert_eq!(row(&s, id, "broken").await["operation_id"], failed["id"]);
    retry(&s, None).await.unwrap();
    let again = refreshed(&s, id, "broken", &failed["id"]).await;
    assert_eq!(again["error_code"], "incus.api_failed");
}

/// A nested default with a replica on `remote` that verified `abc1234`, and the settings `remote` applies.
async fn nested_fixture(s: &TestState) -> (i64, orbit_proto::RoleSettings, Value) {
    let (id, _) = fixture(s).await;
    let project = idb::get(id).await.unwrap().unwrap().project_id;
    let fleet = serde_json::from_value(json!({
        "api":"http://10.42.1.1:8080","nodes":["app-dev"],"memory":"32GiB"
    }))
    .unwrap();
    db::nested_fleets::set(project, Some(&fleet)).await.unwrap();
    db::nested_fleets::mark(id, false).await.unwrap();
    let settings = orbit_proto::RoleSettings {
        nested_fleet: Some(true),
        ..Default::default()
    };
    db::node_settings::set_settings("remote", &settings)
        .await
        .unwrap();
    s.node_states
        .record(applied_report("remote", &settings, true), Utc::now());
    let first = set(s, id, "remote", true).await;
    assert_eq!(done(s, &first).await["status"], "succeeded");
    (id, settings, first["id"].clone())
}

/// Deploys `commit` while `remote` has not reported its settings applied: the refresh fails.
async fn unready_refresh(
    s: &TestState,
    id: i64,
    settings: &orbit_proto::RoleSettings,
    commit: &str,
    before: &Value,
) -> Value {
    s.node_states
        .record(applied_report("remote", settings, false), Utc::now());
    idb::set_seed(id, &format!("seed-{commit}"), commit, Utc::now())
        .await
        .unwrap();
    crate::api::instances::replicas::refresh((**s).clone(), id);
    let failed = refreshed(s, id, "remote", before).await;
    assert_eq!(
        failed["error_code"], "instance.nested_fleet_unavailable",
        "{failed}"
    );
    failed["operation_id"].clone()
}

#[laravel::test(app=replica_app)]
async fn replica_refresh_retries_once_when_a_converge_receipt_shows_the_settings_applied_first(
    app: Application,
) {
    let s = state(&app).await;
    let (id, settings, first) = nested_fixture(&s).await;
    let failed = unready_refresh(&s, id, &settings, "def5678", &first).await;
    // The converge reply arrives before the agent's next report and already shows the settings applied.
    s.node_states
        .record_receipt(applied_report("remote", &settings, true), Utc::now());
    assert_eq!(row(&s, id, "remote").await["operation_id"], failed);
    crate::presence::test_report(&s, applied_report("remote", &settings, true), Utc::now())
        .await
        .unwrap();
    let ready = refreshed(&s, id, "remote", &failed).await;
    assert_eq!(ready["verified_version"], "def5678", "{ready}");
    // Exactly once: a further applied report starts nothing.
    crate::presence::test_report(&s, applied_report("remote", &settings, true), Utc::now())
        .await
        .unwrap();
    crate::api::instances::replicas::retry(&s, Some("remote"))
        .await
        .unwrap();
    assert_eq!(
        row(&s, id, "remote").await["operation_id"],
        ready["operation_id"]
    );

    // A restarted Hub has no report yet: the first one, applied, retries.
    let failed = unready_refresh(&s, id, &settings, "0a0a0a0", &ready["operation_id"]).await;
    s.node_states.forget("remote");
    crate::presence::test_report(&s, applied_report("remote", &settings, true), Utc::now())
        .await
        .unwrap();
    let ready = refreshed(&s, id, "remote", &failed).await;
    assert_eq!(ready["verified_version"], "0a0a0a0", "{ready}");
}

#[laravel::test(app=replica_app)]
async fn replica_transfer_a_node_signal_retried_that_timed_out_again_waits_for_start(
    app: Application,
) {
    use crate::api::instances::replicas::retry;
    let s = state(&app).await;
    let (id, cluster) = fixture(&s).await;
    let first = ended_refresh(id, "remote", cluster, "operation.timed_out").await;
    retry(&s, Some("remote")).await.unwrap();
    let ready = refreshed(&s, id, "remote", &first).await;
    assert_eq!(ready["readiness"], "ready", "{ready}");
    // That node-signal retry timed out too.
    let timed_out = ended_refresh(id, "remote", cluster, "operation.timed_out").await;
    db::sql("UPDATE operations SET params = json_set(params, '$.retry', 'node') WHERE id = ?1")
        .unwrap()
        .bind(timed_out.as_str().unwrap())
        .update()
        .await
        .unwrap();
    retry(&s, Some("remote")).await.unwrap();
    assert_eq!(row(&s, id, "remote").await["operation_id"], timed_out);
    retry(&s, None).await.unwrap();
    let ready = refreshed(&s, id, "remote", &timed_out).await;
    assert_eq!(ready["readiness"], "ready", "{ready}");
}

async fn set_task_settings(node: &str, enabled: Option<bool>, slots: Option<u16>) {
    let mut settings = db::get_node(node).await.unwrap().unwrap().settings;
    settings.task_instances = enabled;
    settings.task_slots = slots;
    db::node_settings::set_settings(node, &settings)
        .await
        .unwrap();
}

/// An awake, active task Instance (a restricted copy of the default) on `node`, which holds one of its `task_slots`.
async fn task_holder(project: i64, default_id: i64, node: &str, name: &str) -> i64 {
    let now = Utc::now();
    let id = idb::insert(
        &idb::NewInstance {
            project_id: project,
            node: node.into(),
            worker_node: None,
            name: name.into(),
            branch: Some(name.into()),
            root: None,
            domain: None,
            source_instance_id: Some(default_id),
            environment: serde_json::Map::new(),
        },
        now,
    )
    .await
    .unwrap()
    .id;
    idb::restrict_guest(id, idb::RestrictedGuestOwner::Task)
        .await
        .unwrap();
    idb::set_status(id, status::ACTIVE, now).await.unwrap();
    id
}

#[laravel::test(app = replica_app)]
async fn linux_task_placement_spreads_to_ready_replica_ignores_ineligible_replicas_and_enforces_task_slots_and_over_ceiling(
    app: Application,
) {
    use orbit_proto::instance::{INSTANCE_NO_ELIGIBLE_TASK_NODE, INSTANCE_TASK_CAPACITY_REACHED};

    let s = state(&app).await;
    let (default_id, cluster) = fixture(&s).await;
    let project = idb::get(default_id).await.unwrap().unwrap().project_id;

    // Replicate a gated seed, then inspect the order sent to the selected task node.
    let commit = "ab12".repeat(10);
    let snapshot = format!("seed-{commit}");
    idb::set_seed(default_id, &snapshot, &commit, Utc::now())
        .await
        .unwrap();
    idb::set_merge_check(default_id, Some("Required checks"), Utc::now())
        .await
        .unwrap();
    idb::set_auto_deploy(default_id, true, 0, Utc::now())
        .await
        .unwrap();

    // Add a third Linux app-dev node `sabre` in the same cluster plus a non-Linux node with leftover settings.
    for (node, host) in [("sabre", "10.44.0.9"), ("nonlinux", "10.44.0.10")] {
        db::insert_node(node, host, &["app-dev".into()], Utc::now())
            .await
            .unwrap();
        db::set_role(node, "app-dev", "active", Utc::now())
            .await
            .unwrap();
        db::record_seal_key(node, &s.bus.agent().unwrap().seal_key(node))
            .await
            .unwrap();
        crate::presence::test_seen(node, "0.1.0", Utc::now())
            .await
            .unwrap();
        clusters::add_member(cluster, node, Utc::now())
            .await
            .unwrap();
    }

    // Bring `remote` and `sabre` replicas ready; `broken` fails verification and must never be picked.
    let remote_rep = set(&s, default_id, "remote", true).await;
    assert_eq!(done(&s, &remote_rep).await["status"], "succeeded");
    let sabre_rep = set(&s, default_id, "sabre", true).await;
    assert_eq!(done(&s, &sabre_rep).await["status"], "succeeded");
    let broken_rep = set(&s, default_id, "broken", true).await;
    assert_eq!(done(&s, &broken_rep).await["status"], "failed");
    // Give `nonlinux` a ready replica first, then mutate its platform in DB to simulate leftover settings.
    let nl_rep = set(&s, default_id, "nonlinux", true).await;
    assert_eq!(done(&s, &nl_rep).await["status"], "succeeded");
    set_task_settings("nonlinux", Some(true), Some(4)).await;
    db::node_settings::set_platform("nonlinux", "macos")
        .await
        .unwrap();

    // 1. Fail-fast `instance.no_eligible_task_node` when zero candidates are opted in.
    set_task_settings("dev", Some(false), None).await;
    set_task_settings("remote", Some(false), Some(2)).await;
    set_task_settings("sabre", None, None).await;
    set_task_settings("broken", Some(false), None).await;
    let err = super::super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(project, "task-none"),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, INSTANCE_NO_ELIGIBLE_TASK_NODE);

    // Opting in only `broken` (whose replica failed) never selects `broken`: returns retryable 429.
    set_task_settings("broken", Some(true), Some(2)).await;
    let err = super::super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(project, "task-broken-only"),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, INSTANCE_TASK_CAPACITY_REACHED);
    assert_eq!(err.status(), StatusCode::TOO_MANY_REQUESTS);

    // 2. Opt in `dev` (slots=2) and `remote` (slots=2); keep `sabre` unconfigured (must never be chosen).
    set_task_settings("dev", Some(true), Some(2)).await;
    set_task_settings("remote", Some(true), Some(2)).await;
    // Also verify broken replica is ignored even though opted in: with `dev` and `remote` full, returns 429.
    // Two feature Instances on `dev` never count; two task Instances fill it (2/2), so `remote` (0/2) is chosen first!
    for name in ["feat-a", "feat-b"] {
        let (st, body) = create(&s, json!({"project": "shop", "node": "dev", "name": name})).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{body}");
        assert_eq!(done(&s, &body["data"]).await["status"], "succeeded");
    }
    assert_eq!(idb::awake_linux_task_slots("dev").await.unwrap(), 0);
    for name in ["held-a", "held-b"] {
        task_holder(project, default_id, "dev", name).await;
    }
    assert_eq!(idb::awake_linux_task_slots("dev").await.unwrap(), 2);
    let (task1_id, task1_op) = super::super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(project, "task-r1"),
    )
    .await
    .unwrap();
    assert_eq!(
        done(&s, &json!({"id": task1_op.id.to_string()})).await["status"],
        "succeeded"
    );
    let task1 = idb::get(task1_id).await.unwrap().unwrap();
    assert_eq!(task1.node, "remote", "placed onto ready opted-in replica");
    assert_eq!(task1.source_instance_id, Some(default_id));
    assert!(idb::restricted_guest(task1_id).await.unwrap());
    let order = s
        .bus
        .agent()
        .unwrap()
        .runs()
        .into_iter()
        .find(|r| r.kind == action::INSTANCE_CREATE && r.params["instance_id"] == task1_id)
        .expect("agent create order for remote task");
    assert_eq!(order.node, "remote");
    assert_eq!(order.params["source"]["instance_id"], default_id);
    assert_eq!(
        order.params["source"]["replica"]["generation"],
        remote_rep["id"]
    );
    assert_eq!(order.params["source"]["snapshot"], snapshot);
    // This Project runs no nested fleet, so its task copies stay at the gated seed.
    assert_eq!(order.params.get("base_branch"), Some(&Value::Null));
    assert!(order.params["agent_home_files"].is_array());

    // 3. Stale/disabled replica check: disable `remote` and make `dev` full (2/2) -> 429 (never selects `sabre`, `broken`, `nonlinux`).
    let dis = set(&s, default_id, "remote", false).await;
    assert_eq!(done(&s, &dis).await["status"], "succeeded");
    let err = super::super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(project, "task-full"),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, INSTANCE_TASK_CAPACITY_REACHED);
    assert_eq!(err.status(), StatusCode::TOO_MANY_REQUESTS);

    // 4. Task-slot capacity & over-ceiling guard (`4/3 -> 3/3` still refuses; `3/3 -> 2/3` admits).
    set_task_settings("dev", Some(true), Some(3)).await;
    set_task_settings("broken", Some(false), None).await;
    set_task_settings("remote", Some(false), None).await;
    // Feature Instances are still allowed above `task_slots` and never count against it: four on a 3-slot node.
    for name in ["feat-c", "feat-d"] {
        let (st, body) = create(&s, json!({"project": "shop", "node": "dev", "name": name})).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{body}");
        assert_eq!(done(&s, &body["data"]).await["status"], "succeeded");
    }
    assert_eq!(idb::awake_linux_task_slots("dev").await.unwrap(), 2);
    let mut extra_ids = Vec::new();
    for name in ["held-c", "held-d"] {
        extra_ids.push(task_holder(project, default_id, "dev", name).await);
    }
    assert_eq!(idb::awake_linux_task_slots("dev").await.unwrap(), 4);
    let err = super::super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(project, "task-over"),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, INSTANCE_TASK_CAPACITY_REACHED);
    // Drop from 4/3 to 3/3: still strictly not below cap -> still refuses 429!
    idb::set_power(extra_ids[0], idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    assert_eq!(idb::awake_linux_task_slots("dev").await.unwrap(), 3);
    let err = super::super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(project, "task-at-cap"),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, INSTANCE_TASK_CAPACITY_REACHED);
    // Drop from 3/3 to 2/3: now admits!
    idb::set_power(extra_ids[1], idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    assert_eq!(idb::awake_linux_task_slots("dev").await.unwrap(), 2);
    let (admitted_id, admitted_op) = super::super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(project, "task-under-cap"),
    )
    .await
    .unwrap();
    assert_eq!(
        done(&s, &json!({"id": admitted_op.id.to_string()})).await["status"],
        "succeeded"
    );
    assert_eq!(idb::get(admitted_id).await.unwrap().unwrap().node, "dev");

    // 5. Load-spreading ratio + Conn-port exhaustion skipping:
    // `dev` is 3/4 (75%), `sabre` is opted in at 0/2 (0%) with ready replica -> picks `sabre` (lower ratio).
    set_task_settings("dev", Some(true), Some(4)).await;
    set_task_settings("sabre", Some(true), Some(2)).await;
    let (spread_id, spread_op) = super::super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(project, "task-spread"),
    )
    .await
    .unwrap();
    assert_eq!(
        done(&s, &json!({"id": spread_op.id.to_string()})).await["status"],
        "succeeded"
    );
    assert_eq!(idb::get(spread_id).await.unwrap().unwrap().node, "sabre");
    // Exhaust all Conn ports on `sabre` (still 1/2 = 50% < dev 3/4 = 75%): placement skips `sabre` cleanly and picks `dev`!
    let (first_port, last_port) = s.conn_ports;
    for port in first_port..=last_port {
        let _ = crate::db::conn::hold_port(default_id, "sabre", port, Utc::now()).await;
    }
    let (fallback_id, fallback_op) = super::super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(project, "task-skip-port"),
    )
    .await
    .unwrap();
    assert_eq!(
        done(&s, &json!({"id": fallback_op.id.to_string()})).await["status"],
        "succeeded"
    );
    assert_eq!(
        idb::get(fallback_id).await.unwrap().unwrap().node,
        "dev",
        "skipped Conn-port-exhausted replica and placed on dev"
    );
}

/// While the default deploys behind a merge check, a new nested task copy starts at the default branch, from the local
/// seed and from a replica; the seed it is made of is unchanged. A nested feature copy still starts at the seed.
#[laravel::test(app = replica_app)]
async fn nested_task_copies_of_a_gated_default_start_at_the_default_branch(app: Application) {
    let s = state(&app).await;
    let (default_id, settings, _) = nested_fixture(&s).await;
    let project = idb::get(default_id).await.unwrap().unwrap().project_id;
    let commit = "ab12".repeat(10);
    let snapshot = format!("seed-{commit}");
    idb::set_seed(default_id, &snapshot, &commit, Utc::now())
        .await
        .unwrap();
    idb::set_merge_check(default_id, Some("Main deploy ready"), Utc::now())
        .await
        .unwrap();
    idb::set_auto_deploy(default_id, true, 0, Utc::now())
        .await
        .unwrap();
    let replica = set(&s, default_id, "remote", true).await;
    assert_eq!(done(&s, &replica).await["status"], "succeeded");
    db::node_settings::set_settings("dev", &settings)
        .await
        .unwrap();
    let order = |id: i64| {
        s.bus
            .agent()
            .unwrap()
            .runs()
            .into_iter()
            .find(|r| r.kind == action::INSTANCE_CREATE && r.params["instance_id"] == id)
            .expect("the copy's create order")
    };

    for (node, other) in [("dev", "remote"), ("remote", "dev")] {
        set_task_settings(other, Some(false), None).await;
        set_task_settings(node, Some(true), Some(2)).await;
        for name in ["dev", "remote"] {
            let applied = db::get_node(name).await.unwrap().unwrap().settings;
            s.node_states
                .record(applied_report(name, &applied, true), Utc::now());
        }
        let (id, op) = super::super::clone_restricted(
            &s,
            idb::RestrictedGuestOwner::Task,
            restricted(project, &format!("task-{node}")),
        )
        .await
        .unwrap();
        assert_eq!(
            done(&s, &json!({"id": op.id.to_string()})).await["status"],
            "succeeded"
        );
        let order = order(id);
        assert_eq!(order.node, node);
        assert_eq!(order.params["base_branch"], "main", "{node}");
        assert_eq!(order.params["source"]["snapshot"], snapshot);
        assert_eq!(
            order.params["source"]["replica"].is_object(),
            node == "remote"
        );
        assert!(order.params["nested"].is_object());
        assert!(order.params["agent_home_files"].is_array());
    }

    let (st, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "feature"}),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(done(&s, &body["data"]).await["status"], "succeeded");
    let order = order(body["data"]["input"]["instance_id"].as_i64().unwrap());
    assert!(order.params["nested"].is_object());
    assert_eq!(order.params["base_branch"], Value::Null);
    assert_eq!(order.params["agent_home_files"], Value::Null);
}

#[laravel::test(app = replica_app)]
async fn replica_placed_restricted_clone_keeps_retry_pin_after_opt_out_and_promotion(
    app: Application,
) {
    let s = state(&app).await;
    let (default_id, _) = fixture(&s).await;
    let project = idb::get(default_id).await.unwrap().unwrap().project_id;

    let remote_rep = set(&s, default_id, "remote", true).await;
    assert_eq!(done(&s, &remote_rep).await["status"], "succeeded");
    // Place strictly on `remote` by opting out `dev` and opting in `remote` (slots=1).
    set_task_settings("dev", Some(false), None).await;
    set_task_settings("remote", Some(true), Some(1)).await;

    let (copy_id, created_op) = super::super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(project, "task-remote-pin"),
    )
    .await
    .unwrap();
    assert_eq!(
        done(&s, &json!({"id": created_op.id.to_string()})).await["status"],
        "succeeded"
    );
    let copy = idb::get(copy_id).await.unwrap().unwrap();
    assert_eq!(copy.node, "remote");
    assert_eq!(copy.source_instance_id, Some(default_id));

    // Opt out `remote` AND promote a staged default on `dev` with a different root!
    set_task_settings("remote", Some(false), None).await;
    let staged = idb::insert(
        &idb::NewInstance {
            project_id: project,
            node: "dev".into(),
            worker_node: None,
            name: "shop-staged".into(),
            branch: Some("main".into()),
            root: Some("public".into()),
            domain: None,
            source_instance_id: None,
            environment: serde_json::Map::new(),
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .id;
    idb::set_status(staged, status::ACTIVE, Utc::now())
        .await
        .unwrap();
    idb::set_seed(staged, &format!("seed-{SEED_B}"), SEED_B, Utc::now())
        .await
        .unwrap();
    db::nested_fleets::mark(staged, true).await.unwrap();
    let (st, body) = promote(&s, staged).await;
    assert_eq!(st, StatusCode::OK, "{body}");

    // Retry of the same reserved name MUST keep its recorded placement on `remote` and replay its succeeded create!
    let (replayed_id, replayed_op) = super::super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(project, "task-remote-pin"),
    )
    .await
    .unwrap_or_else(|e| panic!("retry pin must not fail: {}: {}", e.code, e.message));
    assert_eq!(replayed_id, copy_id);
    assert_eq!(replayed_op.id, created_op.id);
    assert_eq!(replayed_op.status, db::Status::Succeeded);
    assert_eq!(create_orders(&s, copy_id), 1, "no second create order");
    let kept = idb::get(copy_id).await.unwrap().unwrap();
    assert_eq!(kept.node, "remote");
    assert_eq!(kept.source_instance_id, Some(default_id));
}

/// The files are the only difference to the clone a caller's create asks for.
fn callers(project: i64, name: &str) -> orbit_extension::RestrictedClone {
    orbit_extension::RestrictedClone {
        files: Vec::new(),
        ..restricted(project, name)
    }
}

/// Ends the relocation as the Hub does, so what waits for its locks goes on.
async fn end_relocation(mut relocation: db::Operation) {
    relocation.status = db::Status::Failed;
    relocation.finished_at = Some(Utc::now());
    db::finish_operation(&relocation).await.unwrap();
}

/// `POST /api/v1/instances` with `restricted: true` and a name, which leaves the node to the Hub.
async fn create_restricted(s: &TestState, name: &str) -> (StatusCode, Value) {
    create(
        s,
        json!({"project": "shop", "name": name, "restricted": true}),
    )
    .await
}

/// A caller's restricted create goes to the first node that can take it, the default's node first, whatever the nodes'
/// task settings and slots are. When none can, it says why the default's node cannot.
#[laravel::test(app = replica_app)]
async fn a_callers_restricted_copy_is_placed_without_task_opt_in_or_slots(app: Application) {
    use orbit_proto::instance::INSTANCE_TASK_CAPACITY_REACHED;

    let s = state(&app).await;
    let (default_id, _) = fixture(&s).await;
    let project = idb::get(default_id).await.unwrap().unwrap().project_id;
    let replica = set(&s, default_id, "remote", true).await;
    assert_eq!(done(&s, &replica).await["status"], "succeeded");
    let replica = set(&s, default_id, "broken", true).await;
    assert_eq!(done(&s, &replica).await["status"], "failed");
    let placed = async |name: &str| {
        let (status, body) = create_restricted(&s, name).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{name}: {body}");
        assert_eq!(done(&s, &body["data"]).await["status"], "succeeded");
        let id = body["data"]["input"]["instance_id"].as_i64().unwrap();
        let owner = idb::guest_owner(id).await.unwrap();
        assert_eq!(owner, Some(idb::RestrictedGuestOwner::Caller));
        assert!(
            db::conn::get(id).await.unwrap().is_some(),
            "a Conn port is reserved"
        );
        idb::get(id).await.unwrap().unwrap()
    };
    let refused = async |name: &str, code: &str| {
        let before = instances().await;
        let (status, body) = create_restricted(&s, name).await;
        assert_eq!(body["error"]["code"], code, "{name}: {body}");
        assert_eq!(status, StatusCode::CONFLICT, "{name}: {body}");
        assert_eq!(instances().await, before, "{name}");
    };

    // Opted out, or opted in with every slot taken: a task waits, the caller's copy starts and takes no slot.
    set_task_settings("dev", Some(false), None).await;
    let copy = placed("opted-out").await;
    assert_eq!(copy.node, "dev");
    assert_eq!(copy.source_instance_id, Some(default_id));
    set_task_settings("dev", Some(true), Some(1)).await;
    set_task_settings("remote", Some(true), Some(1)).await;
    task_holder(project, default_id, "dev", "held-dev").await;
    task_holder(project, default_id, "remote", "held-remote").await;
    for owner in [
        idb::RestrictedGuestOwner::Task,
        idb::RestrictedGuestOwner::ScheduleRun,
    ] {
        let error = super::super::clone_restricted(&s, owner, restricted(project, "waits"))
            .await
            .unwrap_err();
        assert_eq!(error.code, INSTANCE_TASK_CAPACITY_REACHED, "{owner:?}");
    }
    assert_eq!(placed("full").await.node, "dev");
    assert_eq!(
        idb::taken_linux_task_slots("dev", &[], None).await.unwrap(),
        1
    );

    // The Hub still picks the node.
    let (status, body) = create(
        &s,
        json!({"project": "shop", "name": "mine", "restricted": true, "node": "dev"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body["error"]["details"]["node"].is_array(), "{body}");

    // While a relocation empties `dev`, it goes to the ready replica, never to the broken one.
    db::insert_node("elsewhere", "h", &[], Utc::now())
        .await
        .unwrap();
    let relocation = crate::operations::record(
        "elsewhere",
        "node.role_relocate",
        json!({"role": "app-dev", "from": "dev"}),
    )
    .await
    .unwrap();
    let copy = placed("moved-on").await;
    assert_eq!(copy.node, "remote");
    crate::presence::test_go_offline(&s, "remote", Utc::now()).await;
    refused("relocating", "operation.target_busy").await;
    end_relocation(relocation).await;
    crate::presence::test_go_offline(&s, "dev", Utc::now()).await;
    refused("offline", "instance.host_unavailable").await;
    crate::presence::test_seen("dev", "0.1.0", Utc::now())
        .await
        .unwrap();

    // Its Conn port and its seed are as any copy's.
    for port in s.conn_ports.0..=s.conn_ports.1 {
        let _ = db::conn::hold_port(default_id, "dev", port, Utc::now()).await;
    }
    refused("no-port", "conn.port_unavailable").await;
    db::sql("UPDATE instances SET seed_snapshot = NULL WHERE id = ?1")
        .unwrap()
        .bind(default_id)
        .statement()
        .await
        .unwrap();
    refused("no-seed", "instance.default_seed_in_flight").await;
    db::set_role("dev", "app-dev", "failed", Utc::now())
        .await
        .unwrap();
    idb::set_seed(default_id, "seed-abc1234", "abc1234", Utc::now())
        .await
        .unwrap();
    for node in ["remote", "broken"] {
        db::set_role(node, "app-dev", "failed", Utc::now())
            .await
            .unwrap();
    }
    refused("no-node", "instance.no_eligible_task_node").await;
}

/// A caller's failed create is tried again on its own node without a free slot there. The node must still be able to take
/// it, and only the owner it was made for may try.
#[laravel::test(app = replica_app)]
async fn a_callers_failed_create_retries_without_a_slot_on_its_healthy_node_only(app: Application) {
    use idb::RestrictedGuestOwner::{Caller, ScheduleRun, Task};
    use orbit_proto::instance::INSTANCE_TASK_CAPACITY_REACHED;

    let s = state(&app).await;
    let (default_id, _) = fixture(&s).await;
    let project = idb::get(default_id).await.unwrap().unwrap().project_id;
    let retry = async |owner, name: &str| {
        super::super::clone_restricted(&s, owner, callers(project, name))
            .await
            .map_err(|error| error.code)
    };
    let made = async |owner, name: &str| {
        let (id, op) = retry(owner, name).await.unwrap();
        done(&s, &json!({"id": op.id.to_string()})).await;
        idb::set_status(id, status::FAILED, Utc::now())
            .await
            .unwrap();
        id
    };
    let probe = made(Caller, "probe").await;
    let task = made(Task, "task-1").await;
    let run = made(ScheduleRun, "sched-1").await;
    set_task_settings("dev", Some(true), Some(1)).await;
    task_holder(project, default_id, "dev", "held").await;

    // Each owner's record is only its own to retry.
    for (id, name, owner) in [
        (probe, "probe", Caller),
        (task, "task-1", Task),
        (run, "sched-1", ScheduleRun),
    ] {
        for other in [Caller, Task, ScheduleRun] {
            if other != owner {
                let refused = retry(other, name).await.unwrap_err();
                assert_eq!(
                    refused, "instance.placement_conflict",
                    "{owner:?} {other:?}"
                );
            }
        }
        assert_eq!(idb::guest_owner(id).await.unwrap(), Some(owner));
        assert_eq!(create_orders(&s, id), 1);
    }

    // The node must be able to take it.
    crate::presence::test_go_offline(&s, "dev", Utc::now()).await;
    let refused = retry(Caller, "probe").await.unwrap_err();
    assert_eq!(refused, "instance.host_unavailable");
    crate::presence::test_seen("dev", "0.1.0", Utc::now())
        .await
        .unwrap();
    db::insert_node("elsewhere", "h", &[], Utc::now())
        .await
        .unwrap();
    let relocation = crate::operations::record(
        "elsewhere",
        "node.role_relocate",
        json!({"role": "app-dev", "from": "dev"}),
    )
    .await
    .unwrap();
    let refused = retry(Caller, "probe").await.unwrap_err();
    assert_eq!(refused, "operation.target_busy");
    end_relocation(relocation).await;
    let settings = db::get_node("dev").await.unwrap().unwrap().settings;
    let mut report = applied_report("dev", &settings, true);
    report.provider_clis = serde_json::from_value(json!({
        "approved": "synthetic", "failed": "provider_cli.install_failed", "active": {},
    }))
    .unwrap();
    s.node_states.record(report, Utc::now());
    let refused = retry(Caller, "probe").await.unwrap_err();
    assert_eq!(refused, "instance.host_unavailable");
    s.node_states
        .record(applied_report("dev", &settings, true), Utc::now());
    let failed = idb::get(probe).await.unwrap().unwrap();
    assert_eq!(failed.status, status::FAILED);
    assert_eq!(create_orders(&s, probe), 1);

    // The one slot is taken: a task and a run wait for it, the caller's copy does not, opted in or out.
    for (owner, name) in [(Task, "task-1"), (ScheduleRun, "sched-1")] {
        let refused = retry(owner, name).await.unwrap_err();
        assert_eq!(refused, INSTANCE_TASK_CAPACITY_REACHED, "{owner:?}");
    }
    for (enabled, slots, orders) in [(Some(true), Some(1), 2), (Some(false), None, 3)] {
        set_task_settings("dev", enabled, slots).await;
        idb::set_status(probe, status::FAILED, Utc::now())
            .await
            .unwrap();
        let (id, op) = retry(Caller, "probe").await.unwrap();
        assert_eq!(id, probe);
        let ended = done(&s, &json!({"id": op.id.to_string()})).await;
        assert_eq!(ended["status"], "succeeded", "{ended}");
        assert_eq!(create_orders(&s, probe), orders);
        let retried = idb::get(probe).await.unwrap().unwrap();
        assert_eq!(
            (retried.node.as_str(), retried.status.as_str()),
            ("dev", status::ACTIVE)
        );
    }
}

/// A caller's copy of a nested default needs a node that is ready for nested fleets, when it is made and when it is tried
/// again.
#[laravel::test(app = replica_app)]
async fn a_callers_nested_copy_needs_a_node_ready_for_nested_fleets(app: Application) {
    let s = state(&app).await;
    let (default_id, settings, _) = nested_fixture(&s).await;
    let project = idb::get(default_id).await.unwrap().unwrap().project_id;
    let ready = |node: &str, applied: bool| {
        s.node_states
            .record(applied_report(node, &settings, applied), Utc::now());
    };
    // Only `remote` hosts nested fleets, and no node takes tasks.
    ready("remote", false);
    let (status, body) = create_restricted(&s, "nested").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["error"]["code"], "instance.nested_fleet_unavailable",
        "{body}"
    );
    ready("remote", true);
    let (status, body) = create_restricted(&s, "nested").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    done(&s, &body["data"]).await;
    let id = body["data"]["input"]["instance_id"].as_i64().unwrap();
    assert_eq!(idb::get(id).await.unwrap().unwrap().node, "remote");
    assert_eq!(db::nested_fleets::instance(id).await.unwrap(), Some(false));

    // The default's own node hosts them now too: ready for a new copy, then no longer when the copy is tried again.
    db::node_settings::set_settings("dev", &settings)
        .await
        .unwrap();
    ready("dev", true);
    let (status, body) = create_restricted(&s, "nested-dev").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    done(&s, &body["data"]).await;
    let id = body["data"]["input"]["instance_id"].as_i64().unwrap();
    assert_eq!(idb::get(id).await.unwrap().unwrap().node, "dev");
    idb::set_status(id, status::FAILED, Utc::now())
        .await
        .unwrap();
    ready("dev", false);
    let retry = async || {
        let owner = idb::RestrictedGuestOwner::Caller;
        super::super::clone_restricted(&s, owner, callers(project, "nested-dev")).await
    };
    let refused = retry().await.unwrap_err();
    assert_eq!(refused.code, "instance.nested_fleet_unavailable");
    ready("dev", true);
    let (again, op) = retry().await.unwrap();
    assert_eq!(again, id);
    done(&s, &json!({"id": op.id.to_string()})).await;
}

/// Core's refusal of a task copy, as its error envelope; a refused copy leaves no Instance.
async fn refused(s: &TestState, clone: orbit_extension::RestrictedClone) -> Value {
    let name = clone.name.clone();
    let project = clone.project;
    let error = super::super::clone_restricted(s, idb::RestrictedGuestOwner::Task, clone)
        .await
        .unwrap_err()
        .body();
    assert!(
        idb::by_name(project, &name).await.unwrap().is_none(),
        "a refused copy leaves no Instance: {error}"
    );
    error["error"].clone()
}

/// An interactive web task's copy, placed by core like every Linux task copy, reserves its preview as the copy's own
/// private Route under the configured suffix; a retry replays it, a held domain refuses it, and a package takes none.
#[laravel::test(app = replica_app)]
async fn a_task_copy_preview_is_its_own_private_route_wherever_core_places_it(app: Application) {
    let s = state(&app).await;
    let (id, _) = fixture(&s).await;
    let project = idb::get(id).await.unwrap().unwrap().project_id;
    let preview = |project, name: &str| orbit_extension::RestrictedClone {
        preview: true,
        ..restricted(project, name)
    };

    let (copy, op) = super::super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        preview(project, "task-1-a"),
    )
    .await
    .unwrap();
    assert_eq!(done(&s, &json!({"id": op.id})).await["status"], "succeeded");
    let made = idb::get(copy).await.unwrap().unwrap();
    assert_eq!(made.node, "dev", "core placed it; the caller named no node");
    assert_eq!(made.domain.as_deref(), Some("task-1-a.orbit"));
    assert_eq!(made.source_instance_id, Some(id));
    let routes = db::routes::for_instance(copy).await.unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(
        (
            routes[0].domain.as_str(),
            routes[0].publication.as_str(),
            routes[0].status.as_str()
        ),
        ("task-1-a.orbit", "private", "active")
    );
    // A retry replays the same copy; it never makes a second one.
    let (again, _) = super::super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        preview(project, "task-1-a"),
    )
    .await
    .unwrap();
    assert_eq!(again, copy);

    // A preview domain another Route holds fails the copy: no Instance, no other name.
    db::routes::insert(
        &db::routes::NewRoute {
            domain: "task-4-d.orbit".into(),
            publication: "private".into(),
            node: "dev".into(),
            instance_id: None,
            web_root: None,
            upstream: Some("127.0.0.1:9".into()),
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    let e = refused(&s, preview(project, "task-4-d")).await;
    assert_eq!(e["code"], "route.domain_conflict", "{e}");

    // A package serves no web pages, so its copy takes no preview.
    let package = instance_on("dev", "lib", "laravel-package", status::ACTIVE).await;
    idb::set_seed(package, "seed-abc1234", "abc1234", Utc::now())
        .await
        .unwrap();
    let lib = idb::get(package).await.unwrap().unwrap().project_id;
    let e = refused(&s, preview(lib, "task-5-e")).await;
    assert_eq!(e["code"], "validation.failed", "{e}");
}

#[laravel::test(app=replica_app)]
async fn replica_refresh_and_retry_defer_during_hub_release_and_node_converge_then_wake(
    app: Application,
) {
    use crate::api::instances::replicas::retry;
    let s = state(&app).await;
    let (id, _) = fixture(&s).await;
    let first = set(&s, id, "remote", true).await;
    assert_eq!(done(&s, &first).await["status"], "succeeded");

    // 1. While a `hub.release` is running, automatic refresh and retry defer instead of
    //    starting a transfer that the Hub restart would kill with `operation.interrupted`.
    let mut gw_release = crate::operations::record(
        "dev",
        crate::operations::kinds::HUB_RELEASE,
        json!({"commit": "1".repeat(40), "trigger": "deploy", "restore_database": false}),
    )
    .await
    .unwrap();
    idb::set_seed(id, "seed-def5678", "def5678", Utc::now())
        .await
        .unwrap();
    crate::api::instances::replicas::refresh((*s).clone(), id);
    retry(&s, None).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        row(&s, id, "remote").await["operation_id"],
        first["id"],
        "automatic replica refresh must defer while hub.release is open"
    );

    // Settling the `hub.release` wakes deferred replicas automatically via `retry_all_replicas`.
    gw_release.status = db::Status::Succeeded;
    gw_release.finished_at = Some(Utc::now());
    db::finish_operation(&gw_release).await.unwrap();
    let after_gw = refreshed(&s, id, "remote", &first["id"]).await;
    assert_eq!(after_gw["readiness"], "ready", "{after_gw}");
    assert_eq!(after_gw["verified_version"], "def5678");

    // 2. While a multi-node `node.converge` targets the source node, automatic refresh and retry
    //    defer instead of opening a source relay that triggers `tool.agent_update_busy`.
    let mut converge = crate::operations::record(
        crate::operations::kinds::CONVERGE_MANY,
        crate::operations::kind::NODE_CONVERGE,
        json!({"nodes": ["dev", "remote"], "full": false}),
    )
    .await
    .unwrap();
    idb::set_seed(id, "seed-9999999", "9999999", Utc::now())
        .await
        .unwrap();
    crate::api::instances::replicas::refresh((*s).clone(), id);
    retry(&s, Some("dev")).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        row(&s, id, "remote").await["operation_id"],
        after_gw["operation_id"],
        "automatic replica refresh must defer while node.converge holds source/destination"
    );

    // Settling `node.converge` wakes deferred replicas automatically via `retry_replicas`.
    converge.status = db::Status::Succeeded;
    converge.finished_at = Some(Utc::now());
    db::finish_operation(&converge).await.unwrap();
    let after_converge = refreshed(&s, id, "remote", &after_gw["operation_id"]).await;
    assert_eq!(after_converge["readiness"], "ready", "{after_converge}");
    assert_eq!(after_converge["verified_version"], "9999999");
}

#[laravel::test(app=replica_app)]
async fn deferred_wakeup_and_hub_release_settlement_respect_non_readiness_and_timeout_guards(
    app: Application,
) {
    use crate::api::instances::replicas::{retry, retry_deferred};
    let s = state(&app).await;
    let (id, cluster) = fixture(&s).await;

    // 1. Non-readiness errors on the current seed (`instance.replica_capacity`, `instance.replica_lan`)
    //    must NOT be retried by `retry_deferred` or by `hub.release` settlement.
    for code in ["instance.replica_capacity", "instance.replica_lan"] {
        let failed_id = ended_refresh(id, "remote", cluster, code).await;
        retry_deferred(&s).await.unwrap();
        assert_eq!(
            row(&s, id, "remote").await["operation_id"],
            failed_id,
            "retry_deferred must not retry permanent error {code}"
        );

        let mut gw_release = crate::operations::record(
            "dev",
            crate::operations::kinds::HUB_RELEASE,
            json!({"commit": "2".repeat(40), "trigger": "deploy", "restore_database": false}),
        )
        .await
        .unwrap();
        gw_release.status = db::Status::Succeeded;
        gw_release.finished_at = Some(Utc::now());
        db::finish_operation(&gw_release).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            row(&s, id, "remote").await["operation_id"],
            failed_id,
            "hub.release settlement must not retry permanent error {code}"
        );
    }

    // 2. A repeated node-retried timeout (`retry: "node"` + `operation.timed_out`) must ALSO not
    //    be retried by `retry_deferred` or `hub.release` settlement, while Hub boot
    //    (`retry(&s, None)`) still retries it.
    let timed_out_again = ended_refresh(id, "remote", cluster, "operation.timed_out").await;
    db::sql("UPDATE operations SET params = json_set(params, '$.retry', 'node') WHERE id = ?1")
        .unwrap()
        .bind(timed_out_again.as_str().unwrap())
        .update()
        .await
        .unwrap();
    retry_deferred(&s).await.unwrap();
    assert_eq!(
        row(&s, id, "remote").await["operation_id"],
        timed_out_again,
        "retry_deferred must respect the timed_out_again guard"
    );

    // Hub boot (`startup = true`) still retries all non-verified failures.
    retry(&s, None).await.unwrap();
    let ready = refreshed(&s, id, "remote", &timed_out_again).await;
    assert_eq!(ready["readiness"], "ready", "{ready}");
}

#[laravel::test(app=replica_app)]
async fn replica_inner_refresh_prefers_the_last_distinct_verified_commit(app: Application) {
    let s = state(&app).await;
    let (id, _, first) = nested_fixture(&s).await;
    let offers = |generation: &Value| {
        s.bus
            .agent()
            .unwrap()
            .runs()
            .into_iter()
            .filter(|r| {
                r.params["plan"]["generation"] == *generation
                    && r.params["action"]["step"] == "offer"
            })
            .map(|r| r.params["action"].clone())
            .collect::<Vec<_>>()
    };
    let initial = offers(&first);
    assert_eq!(initial[1]["inner_transfer"], "zfs_refresh");
    assert!(initial[1].get("inner_base_snapshot").is_none());

    let a = "a".repeat(40);
    let b = "b".repeat(40);
    for (commit, base) in [
        (a.as_str(), None), // The fixture's abbreviated version is not a full SHA.
        (&a, None),         // Same-commit retake.
        (&b, Some(format!("seed-{a}"))),
        ("0000001", None), // Snapshot-only destination.
    ] {
        idb::set_seed(id, &format!("seed-{commit}"), commit, Utc::now())
            .await
            .unwrap();
        let op = set(&s, id, "remote", true).await;
        assert_eq!(done(&s, &op).await["status"], "succeeded");
        let actions = offers(&op["id"]);
        assert!(actions[0].get("inner_base_snapshot").is_none());
        assert_eq!(
            actions[1]["inner_transfer"] == "zfs_refresh",
            commit != "0000001"
        );
        assert_eq!(
            actions[1].get("inner_base_snapshot"),
            base.map(Value::String).as_ref()
        );
    }
}

#[laravel::test(app=replica_app)]
async fn replication_negotiates_each_inner_offer_without_remembering_node_capabilities(
    app: Application,
) {
    let s = state(&app).await;
    let (id, _, _) = nested_fixture(&s).await;
    // Old destination, non-ZFS, inner-only with old source, both modes, root only.
    for (commit, requested, refresh) in [
        ("0000001", false, false),
        ("0000002", false, false),
        ("0000003", true, false),
        ("0000004", true, true),
        ("0000005", false, false),
    ] {
        idb::set_seed(id, &format!("seed-{commit}"), commit, Utc::now())
            .await
            .unwrap();
        let op = set(&s, id, "remote", true).await;
        let result = done(&s, &op).await;
        assert_eq!(result["status"], "succeeded", "{result}");
        assert_replica_timings(&result["result"], true);
        let actions: Vec<_> = s
            .bus
            .agent()
            .unwrap()
            .runs()
            .into_iter()
            .filter(|r| r.params["plan"]["generation"] == op["id"])
            .map(|r| r.params["action"].clone())
            .collect();
        assert_eq!(actions[0]["inner_transfer"], "zfs_refresh");
        assert_eq!(actions[2]["part"], "container");
        assert_eq!(actions[2]["inner_transfer"] == "zfs_refresh", requested);
        assert!(actions[2].get("inner_base_snapshot").is_none());
        assert!(actions[3]["offer"].get("inner_transfer").is_none());
        assert_eq!(
            actions[3]["step"],
            if matches!(commit, "0000004" | "0000005") {
                "pull_root_refresh"
            } else {
                "pull"
            }
        );
        assert_eq!(actions[4]["step"], "finish");
        assert_eq!(actions[4]["part"], "container");
        assert_eq!(actions[5]["step"], "offer");
        assert_eq!(actions[5]["part"], "inner");
        assert_eq!(actions[5]["inner_transfer"] == "zfs_refresh", requested);
        assert_eq!(
            actions[6]["step"],
            if refresh {
                "pull_inner_refresh"
            } else {
                "pull"
            }
        );
    }
    idb::delete(id).await.unwrap();
    let stages: Vec<_> = db::replicas::pending()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.stage.is_some())
        .collect();
    assert_eq!(
        stages.len(),
        3,
        "two inner obligations and one destination root across all generations"
    );
    assert!(stages.iter().all(|r| match r.stage {
        Some(Stage::Root) => !r.staging && r.plan.snapshot == "seed-0000005",
        _ => r.plan.snapshot == "seed-0000004",
    }));
    assert!(
        crate::operations::replicas::cleanup(&s).await.unwrap(),
        "a generation-only receipt must not acknowledge stage cleanup"
    );
    let left = db::replicas::pending().await.unwrap();
    assert_eq!(left.len(), 1);
    assert!(left[0].stage.is_some() && left[0].staging);
    assert!(!crate::operations::replicas::cleanup(&s).await.unwrap());
    assert!(db::replicas::pending().await.unwrap().is_empty());
}

#[laravel::test(app=replica_app)]
async fn replica_overlap_defers_the_inner_offer_until_a_slow_root_finishes(app: Application) {
    let s = state(&app).await;
    let (id, _, _) = nested_fixture(&s).await;
    let agent = s.bus.agent().unwrap();
    for commit in ["0000006", "0000007"] {
        idb::set_seed(id, &format!("seed-{commit}"), commit, Utc::now())
            .await
            .unwrap();
        let completed = agent
            .runs()
            .iter()
            .filter(|r| r.kind == action::INSTANCE_REPLICA)
            .count();
        agent.hold_nth_kind(action::INSTANCE_REPLICA, completed + 4);
        let op = set(&s, id, "remote", true).await;
        // Neither receipt can arrive until both peers have the order.
        while agent.pending_count() < 2 {
            agent.wait_for_held_receipt().await;
        }
        let runs = || {
            agent
                .runs()
                .into_iter()
                .filter(|r| r.params["plan"]["generation"] == op["id"])
                .collect::<Vec<_>>()
        };
        let orders = runs();
        assert_eq!(orders.len(), 5);
        let root = orders
            .iter()
            .find(|r| r.params["action"]["step"] == "pull_root_refresh")
            .unwrap();
        let inner = orders
            .iter()
            .find(|r| r.params["action"]["step"] == "stage_inner")
            .unwrap();
        assert_eq!(inner.node, "dev");
        assert!(inner.params["action"].get("recipient").is_none());
        let tracked = db::sql("SELECT count(*) FROM instance_replica_resources WHERE generation GLOB 'inner-stage:*' AND json_extract(plan,'$.generation')=?1")
            .unwrap().bind(op["id"].as_str().unwrap()).scalar::<i64>().await.unwrap();
        assert_eq!(tracked, Some(2));
        let (early, late) = if commit == "0000007" {
            (root, inner) // Even a failed root must drain the staging order.
        } else {
            (inner, root)
        };
        assert!(s.bus.release_order(&early.order));
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(7000)).await;
        tokio::time::resume();
        assert_eq!(runs().len(), 5);
        agent.hold(false);
        let (node, receipt) = agent.take_pending(&late.order).unwrap();
        assert!(s.bus.deliver_receipt(&node, receipt), "order was cancelled");
        let result = done(&s, &op).await;
        let orders = runs();
        let tail: Vec<_> = orders[5..]
            .iter()
            .map(|r| r.params["action"]["step"].as_str().unwrap())
            .collect();
        if commit == "0000007" {
            assert_eq!(result["error_code"], "incus.api_failed", "{result}");
            assert!(tail.iter().all(|step| *step == "cleanup"));
        } else {
            assert_eq!(result["status"], "succeeded", "{result}");
            assert_replica_timings(&result["result"], true);
            assert_eq!(
                tail,
                [
                    "finish",
                    "offer_staged_inner",
                    "pull_inner_refresh",
                    "finish",
                    "inspect",
                    "verify"
                ]
            );
            // The staging and the offer count together, and the peers get their receipts back without the stats.
            let phases = &result["result"]["phases"];
            assert_eq!(
                phases["inner_offer"]["zfs_lock"],
                json!({"wait_ms":6,"hold_ms":70})
            );
            assert_eq!(
                phases["inner_pull"]["zfs_lock"],
                json!({"wait_ms":0,"hold_ms":9})
            );
            assert!(phases["root_offer"].get("zfs_lock").is_none());
            assert!(
                orders[6].params["action"]["staged"]
                    .get("zfs_lock")
                    .is_none()
            );
            assert!(
                orders[7].params["action"]["offer"]
                    .get("zfs_lock")
                    .is_none()
            );
            assert_eq!(orders[5].params["action"]["operation"], "root");
            assert_eq!(orders[7].params["action"]["offer"]["operation"], "inner");
            assert_eq!(orders[8].params["action"]["part"], "inner");
        }
    }
}

#[laravel::test(app=replica_app)]
async fn replication_disable_waits_for_failed_initial_transfer_before_retiring_stages(
    app: Application,
) {
    use crate::{db::replicas, operations::replicas::cleanup};
    let s = state(&app).await;
    let (id, settings, _) = nested_fixture(&s).await;
    db::node_settings::set_settings("broken", &settings)
        .await
        .unwrap();
    s.node_states
        .record(applied_report("broken", &settings, true), Utc::now());
    let agent = s.bus.agent().unwrap();
    let completed = agent
        .runs()
        .iter()
        .filter(|r| r.kind == action::INSTANCE_REPLICA)
        .count();
    agent.hold_nth_kind(action::INSTANCE_REPLICA, completed + 6);
    let first = set(&s, id, "broken", true).await;
    agent.wait_for_held_receipt().await;
    let held = agent.runs().pop().unwrap();
    assert_eq!(held.params["action"]["part"], "inner");
    let disable = set(&s, id, "broken", false).await;
    assert_eq!(done(&s, &disable).await["status"], "succeeded");
    assert!(
        !replicas::pending()
            .await
            .unwrap()
            .iter()
            .any(|r| r.stage.is_some())
    );
    s.bus.release_held();
    assert_eq!(done(&s, &first).await["status"], "failed");
    let pending = replicas::pending().await.unwrap();
    assert_eq!(pending.iter().filter(|r| r.stage.is_some()).count(), 2);
    assert!(
        pending
            .iter()
            .filter(|r| r.stage.is_some())
            .all(|r| r.plan.destination == "broken" && r.identity.is_none())
    );
    assert!(cleanup(&s).await.unwrap());
    assert!(!cleanup(&s).await.unwrap());
    assert!(replicas::pending().await.unwrap().is_empty());
    assert_eq!(row(&s, id, "remote").await["readiness"], "ready");
}

#[laravel::test(app=replica_app)]
async fn replication_missing_row_retires_stages_only_after_the_transfer_ends(app: Application) {
    use crate::db::replicas;
    let s = state(&app).await;
    let (id, _, _) = nested_fixture(&s).await;
    let pending = replicas::pending().await.unwrap();
    assert!(!pending.iter().any(|r| r.stage.is_some()));
    let plan = &pending.iter().find(|r| r.staging).unwrap().recorded;
    assert!(!replicas::stage_retired(plan, Stage::Inner).await.unwrap());

    let mut op = crate::operations::record(
        "remote",
        action::INSTANCE_REPLICA,
        json!({"source_instance_id":id,"destination":"remote","enabled":true}),
    )
    .await
    .unwrap();
    db::sql("DELETE FROM instance_replicas WHERE source_id=?1 AND destination=(SELECT id FROM nodes WHERE name = 'remote')")
        .unwrap()
        .bind(id)
        .delete()
        .await
        .unwrap();
    assert!(idb::get(id).await.unwrap().is_some());
    assert!(!replicas::stage_retired(plan, Stage::Inner).await.unwrap());
    assert!(
        !replicas::pending()
            .await
            .unwrap()
            .iter()
            .any(|r| r.stage.is_some())
    );

    op.status = db::Status::Failed;
    op.finished_at = Some(Utc::now());
    db::finish_operation(&op).await.unwrap();
    assert!(replicas::stage_retired(plan, Stage::Inner).await.unwrap());
    let pending = replicas::pending().await.unwrap();
    assert_eq!(pending.iter().filter(|r| r.stage.is_some()).count(), 2);
}

#[laravel::test(app=replica_app)]
async fn replication_replacing_the_default_retires_only_the_old_pair(app: Application) {
    use crate::db::replicas;
    let s = state(&app).await;
    let (old, _, _) = nested_fixture(&s).await;
    let new = seeded("shop", "shop-staged", None).await;
    db::nested_fleets::mark(new, true).await.unwrap();
    idb::set_seed(new, "seed-def5678", "def5678", Utc::now())
        .await
        .unwrap();
    let (status, body) = promote(&s, new).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let op = set(&s, new, "remote", true).await;
    assert_eq!(done(&s, &op).await["status"], "succeeded");
    assert!(idb::get(old).await.unwrap().is_some());
    assert!(
        replicas::list(old, Some("remote"))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(replicas::list(new, Some("remote")).await.unwrap()[0].enabled);

    let pending = replicas::pending().await.unwrap();
    let stages: Vec<_> = pending.iter().filter(|r| r.stage.is_some()).collect();
    assert_eq!(stages.len(), 2);
    assert!(stages.iter().all(|r| r.plan.instance_id == old as u64));
    assert!(
        replicas::stage_retired(&stages[0].recorded, Stage::Inner)
            .await
            .unwrap()
    );
    let active = pending
        .iter()
        .find(|r| r.plan.instance_id == new as u64)
        .unwrap();
    for (resource, retired) in [(stages[0], true), (active, false)] {
        replicas::track_stage(&resource.plan, Stage::Source)
            .await
            .unwrap();
        assert_eq!(
            replicas::stage_retired(&resource.recorded, Stage::Source)
                .await
                .unwrap(),
            retired
        );
    }
    assert!(
        !replicas::stage_retired(&active.recorded, Stage::Inner)
            .await
            .unwrap()
    );
}

#[laravel::test(app=replica_app)]
async fn replica_root_cleanup_requires_a_terminal_transfer_and_root_receipt(app: Application) {
    use crate::{db::replicas, operations::replicas::cleanup};
    let s = state(&app).await;
    let (id, _) = fixture(&s).await;
    idb::set_seed(id, "seed-0000005", "0000005", Utc::now())
        .await
        .unwrap();
    let agent = s.bus.agent().unwrap();
    agent.hold_nth_kind(action::INSTANCE_REPLICA, 4);
    let first = set(&s, id, "broken", true).await;
    agent.wait_for_held_receipt().await;
    let pull = agent.runs().pop().unwrap().params;
    assert_eq!(pull["action"]["step"], "pull_root_refresh");
    let plan = replicas::recorded(&serde_json::from_value(pull["plan"].clone()).unwrap())
        .await
        .unwrap();
    let count = db::sql("SELECT count(*) FROM instance_replica_resources WHERE generation GLOB 'root-stage:*' AND staging=0").unwrap().scalar::<i64>().await.unwrap();
    assert_eq!(count, Some(1));
    assert!(!replicas::stage_retired(&plan, Stage::Root).await.unwrap());
    let disable = set(&s, id, "broken", false).await;
    assert_eq!(done(&s, &disable).await["status"], "succeeded");
    assert!(!replicas::stage_retired(&plan, Stage::Root).await.unwrap());
    s.bus.release_held();
    assert_eq!(done(&s, &first).await["status"], "failed");
    assert!(replicas::stage_retired(&plan, Stage::Root).await.unwrap());
    assert!(cleanup(&s).await.unwrap());
    assert!(replicas::stage_retired(&plan, Stage::Root).await.unwrap());
    assert!(!cleanup(&s).await.unwrap());
    assert!(replicas::pending().await.unwrap().is_empty());
}

#[laravel::test(app=replica_app)]
async fn replica_root_stage_survives_enabled_intent_and_retires_on_node_cascade(app: Application) {
    use crate::db::replicas;
    let s = state(&app).await;
    let (id, cluster) = fixture(&s).await;
    idb::set_seed(id, "seed-0000005", "0000005", Utc::now())
        .await
        .unwrap();
    let op = set(&s, id, "remote", true).await;
    let result = done(&s, &op).await;
    assert_eq!(result["status"], "succeeded");
    assert_replica_timings(&result["result"], false);
    let pending = replicas::pending().await.unwrap();
    let plan = &pending.iter().find(|r| r.staging).unwrap().recorded;
    assert!(!replicas::stage_retired(plan, Stage::Root).await.unwrap());
    clusters::remove_member(cluster, "remote", Utc::now())
        .await
        .unwrap();
    db::sql("DELETE FROM nodes WHERE name='remote'")
        .unwrap()
        .delete()
        .await
        .unwrap();
    assert!(replicas::list(id, None).await.unwrap().is_empty());
    assert!(replicas::stage_retired(plan, Stage::Root).await.unwrap());
    let stages: Vec<_> = replicas::pending()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.stage.is_some())
        .collect();
    assert_eq!(stages.len(), 1);
    assert_eq!(stages[0].stage, Some(Stage::Root));
    assert!(!stages[0].staging);
}

#[laravel::test(app=replica_app)]
async fn replica_move_retires_only_the_old_source_after_the_new_transfer(app: Application) {
    use crate::{db::replicas, operations::replicas::cleanup};
    let s = state(&app).await;
    let (id, _) = fixture(&s).await;
    idb::set_seed(id, "seed-0000005", "0000005", Utc::now())
        .await
        .unwrap();
    let first = set(&s, id, "remote", true).await;
    assert_eq!(done(&s, &first).await["status"], "succeeded");
    let agent = s.bus.agent().unwrap();
    let runs = agent.runs();
    let old = serde_json::from_value(
        runs.iter()
            .find(|r| r.params["action"]["step"] == "pull_root_refresh")
            .unwrap()
            .params["plan"]
            .clone(),
    )
    .unwrap();

    // The fixture's third Node is a healthy source. Its failure only applies as a destination.
    db::node_settings::set_lan_ip("broken", Some("192.168.42.12".parse().unwrap()))
        .await
        .unwrap();
    idb::move_to(
        id,
        "broken",
        &format!("instance-{id}"),
        "10.44.0.8",
        Utc::now(),
    )
    .await
    .unwrap();
    idb::set_seed(id, "seed-0000005", "0000005", Utc::now())
        .await
        .unwrap();
    let completed = runs
        .iter()
        .filter(|r| r.kind == action::INSTANCE_REPLICA)
        .count();
    agent.hold_nth_kind(action::INSTANCE_REPLICA, completed + 4);
    let second = set(&s, id, "remote", true).await;
    agent.wait_for_held_receipt().await;
    let pull = agent.runs().pop().unwrap().params;
    assert_eq!(pull["action"]["step"], "pull_root_refresh");
    assert_eq!(pull["plan"]["source"], "broken");
    let new = serde_json::from_value(pull["plan"].clone()).unwrap();
    // Each source has its own shared stage. The old one waits for the transfer from the new one.
    for plan in [&old, &new] {
        replicas::track_stage(plan, Stage::Source).await.unwrap();
    }
    let [old, new] = [
        replicas::recorded(&old).await.unwrap(),
        replicas::recorded(&new).await.unwrap(),
    ];
    for plan in [&old, &new] {
        assert!(!replicas::stage_retired(plan, Stage::Source).await.unwrap());
    }
    assert!(!replicas::stage_retired(&old, Stage::Root).await.unwrap());
    s.bus.release_held();
    assert_eq!(done(&s, &second).await["status"], "succeeded");
    for stage in [Stage::Root, Stage::Source] {
        assert!(replicas::stage_retired(&old, stage).await.unwrap());
        assert!(!replicas::stage_retired(&new, stage).await.unwrap());
    }
    assert!(!cleanup(&s).await.unwrap());
    let removed: Vec<_> = agent
        .runs()
        .into_iter()
        .filter(|r| r.params["action"]["step"] == "remove_root_stage")
        .map(|r| r.params["plan"]["source"].clone())
        .collect();
    assert_eq!(removed, [json!("dev")]);
    assert!(!replicas::stage_retired(&old, Stage::Root).await.unwrap());
    let disable = set(&s, id, "remote", false).await;
    assert_eq!(done(&s, &disable).await["status"], "succeeded");
    assert!(replicas::stage_retired(&new, Stage::Root).await.unwrap());
}

/// [`nested_fixture`] with a second working destination, `sabre`.
async fn two_destinations(s: &TestState) -> i64 {
    let (id, settings, _) = nested_fixture(s).await;
    let cluster = clusters::membership("dev").await.unwrap().unwrap();
    db::insert_node("sabre", "10.44.0.9", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    db::set_role("sabre", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    db::record_seal_key("sabre", &s.bus.agent().unwrap().seal_key("sabre"))
        .await
        .unwrap();
    crate::presence::test_seen("sabre", "0.1.0", Utc::now())
        .await
        .unwrap();
    clusters::add_member(cluster.cluster_id.unwrap(), "sabre", Utc::now())
        .await
        .unwrap();
    db::node_settings::set_settings("sabre", &settings)
        .await
        .unwrap();
    s.node_states
        .record(applied_report("sabre", &settings, true), Utc::now());
    id
}

async fn seeded_at(id: i64, commit: &str) {
    idb::set_seed(id, &format!("seed-{commit}"), commit, Utc::now())
        .await
        .unwrap();
}

/// The orders of Operation `op`, in the order the fake agents ran them.
fn orders(s: &TestState, op: &Value) -> Vec<crate::bus::fake::Run> {
    let mut runs = s.bus.agent().unwrap().runs();
    runs.retain(|r| r.params["plan"]["generation"] == op["id"]);
    runs
}

fn steps(s: &TestState, op: &Value) -> Vec<String> {
    orders(s, op)
        .iter()
        .map(|r| r.params["action"]["step"].as_str().unwrap().to_owned())
        .collect()
}

fn order(s: &TestState, op: &Value, step: &str) -> Value {
    orders(s, op)
        .into_iter()
        .find(|r| r.params["action"]["step"] == step)
        .unwrap_or_else(|| panic!("no {step} in {:?}", steps(s, op)))
        .params["action"]
        .clone()
}

/// Delivers every held receipt except those `keep` names, until `done`.
async fn drive(
    s: &TestState,
    keep: impl Fn(&crate::bus::fake::Run) -> bool,
    done: impl Fn() -> bool,
) {
    let deliver = async {
        while !done() {
            for run in s.bus.agent().unwrap().runs() {
                if !keep(&run) {
                    s.bus.release_order(&run.order);
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(20), deliver)
        .await
        .expect("the transfers reached the expected step");
}

fn source_stage_key(id: i64) -> crate::locks::Key {
    crate::locks::Key::new(
        crate::locks::ResourceKind::Extension("replica-source-stage"),
        format!("{id}:dev"),
    )
}

const ROOT_DONE: [&str; 5] = ["probe", "inspect", "offer", "pull_root_refresh", "finish"];

#[laravel::test(app=replica_app)]
async fn replica_destinations_share_one_source_stage_and_receive_one_after_the_other(
    app: Application,
) {
    let s = state(&app).await;
    let id = two_destinations(&s).await;
    let (one, two, three) = (shared(1), shared(2), shared(3));
    seeded_at(id, &one).await;
    let mut behind = Value::Null;
    for node in ["remote", "sabre"] {
        behind = set(&s, id, node, true).await;
        assert_eq!(done(&s, &behind).await["status"], "succeeded");
    }
    // Away for the second seed, so its refresh fails and it stays at the first.
    s.presence.forget("sabre");
    seeded_at(id, &two).await;
    let op = set(&s, id, "remote", true).await;
    assert_eq!(done(&s, &op).await["status"], "succeeded");
    let failed = refreshed(&s, id, "sabre", &behind["id"]).await;
    assert_eq!(failed["error_code"], "node.offline");
    crate::presence::test_seen("sabre", "0.1.0", Utc::now())
        .await
        .unwrap();
    seeded_at(id, &three).await;
    let agent = s.bus.agent().unwrap();
    agent.hold_kind(action::INSTANCE_REPLICA);
    let remote = set(&s, id, "remote", true).await;
    let sending = |r: &crate::bus::fake::Run| {
        r.params["plan"]["generation"] == remote["id"]
            && r.params["action"]["step"] == "pull_inner_refresh"
    };
    drive(&s, sending, || agent.runs().iter().any(sending)).await;

    // The container of the second destination does not wait. Its inner staging does.
    let sabre = set(&s, id, "sabre", true).await;
    drive(&s, sending, || steps(&s, &sabre).len() >= ROOT_DONE.len()).await;
    let settled = std::time::Instant::now() + std::time::Duration::from_millis(100);
    drive(&s, sending, || std::time::Instant::now() > settled).await;
    assert_eq!(steps(&s, &sabre), ROOT_DONE);
    assert!(s.locks.has_claim(&source_stage_key(id)));
    s.bus.release_held();
    for op in [&remote, &sabre] {
        let result = done(&s, op).await;
        assert_eq!(result["status"], "succeeded", "{result}");
        assert_replica_timings(&result["result"], true);
    }

    let runs = agent.runs();
    let position = |op: &Value, step: &str, part: Option<&str>| {
        runs.iter()
            .position(|r| {
                r.params["plan"]["generation"] == op["id"]
                    && r.params["action"]["step"] == step
                    && part.is_none_or(|part| r.params["action"]["part"] == part)
            })
            .unwrap()
    };
    assert!(position(&remote, "finish", Some("inner")) < position(&sabre, "stage_inner", None));
    // Both orders keep what each destination verified last, and each pull names its own.
    let seeds = json!([format!("seed-{one}"), format!("seed-{two}")]);
    assert_eq!(
        order(&s, &remote, "stage_inner")["inner_ancestors"],
        seeds,
        "one behind, one current"
    );
    assert_eq!(
        order(&s, &sabre, "stage_inner")["inner_ancestors"][0],
        seeds[0]
    );
    let base = |op| order(&s, op, "pull_inner_refresh")["inner_base_snapshot"].clone();
    assert_eq!(
        (base(&remote), base(&sabre)),
        (seeds[1].clone(), seeds[0].clone())
    );
    // Every offer is sealed to its own destination.
    let recipient = |op| order(&s, op, "offer_staged_inner")["recipient"].clone();
    assert_eq!(recipient(&remote), agent.seal_key("remote"));
    assert_eq!(recipient(&sabre), agent.seal_key("sabre"));
}

#[laravel::test(app=replica_app)]
async fn replica_checks_seed_and_ancestors_again_after_waiting_for_the_source_stage(
    app: Application,
) {
    let s = state(&app).await;
    let id = two_destinations(&s).await;
    seeded_at(id, &shared(1)).await;
    let op = set(&s, id, "remote", true).await;
    assert_eq!(done(&s, &op).await["status"], "succeeded");
    let wait = async |commit: u8| {
        // A finished transfer refreshes the other destination, which may still use the stage.
        let claim = s.locks.claim([source_stage_key(id)], None).await.unwrap();
        seeded_at(id, &shared(commit)).await;
        let op = set(&s, id, "sabre", true).await;
        drive(&s, |_| false, || steps(&s, &op).len() >= ROOT_DONE.len()).await;
        (claim, op)
    };

    let (claim, op) = wait(2).await;
    db::sql("UPDATE instance_replicas SET verified_version=?1 WHERE destination=(SELECT id FROM nodes WHERE name = 'remote')")
        .unwrap()
        .bind(shared(7))
        .update()
        .await
        .unwrap();
    drop(claim);
    assert_eq!(done(&s, &op).await["status"], "succeeded");
    assert_eq!(
        order(&s, &op, "stage_inner")["inner_ancestors"],
        json!([format!("seed-{}", shared(7))])
    );

    // A seed that arrived meanwhile ends the transfer before it touches the stage.
    let (claim, op) = wait(3).await;
    seeded_at(id, &shared(4)).await;
    drop(claim);
    assert_eq!(done(&s, &op).await["error_code"], "instance.replica_stale");
    assert!(!steps(&s, &op).contains(&"stage_inner".to_owned()));

    // A cancelled transfer stops waiting while another one still holds the stage.
    refreshed(&s, id, "sabre", &op["id"]).await;
    let (claim, op) = wait(5).await;
    assert!(
        s.operation_runs
            .request(op["id"].as_str().unwrap().parse().unwrap())
    );
    assert_eq!(done(&s, &op).await["status"], "cancelled");
    assert!(!steps(&s, &op).contains(&"stage_inner".to_owned()));
    drop(claim);
}

#[laravel::test(app=replica_app)]
async fn replica_destination_with_an_older_agent_gets_the_snapshot_alone_from_a_shared_source(
    app: Application,
) {
    let s = state(&app).await;
    let (id, _, _) = nested_fixture(&s).await;
    seeded_at(id, &older_destination(1)).await;
    let op = set(&s, id, "remote", true).await;
    let result = done(&s, &op).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    let stage = order(&s, &op, "stage_inner");
    assert!(stage.get("inner_ancestors").is_none() && stage["inner_base_snapshot"].is_null());
    let pulls: Vec<_> = steps(&s, &op)
        .into_iter()
        .filter(|step| step.starts_with("pull"))
        .collect();
    assert_eq!(pulls, ["pull", "pull"]);
    let shared = db::sql(
        "SELECT count(*) FROM instance_replica_resources WHERE json_extract(plan,'$.shared_source_stage') IS NOT NULL",
    )
    .unwrap()
    .scalar::<i64>()
    .await
    .unwrap();
    assert_eq!(shared, Some(0));
}

#[laravel::test(app=replica_app)]
async fn replica_shared_source_stage_outlives_legacy_stages_and_all_but_the_last_destination(
    app: Application,
) {
    use crate::{db::replicas, operations::replicas::cleanup};
    let s = state(&app).await;
    let id = two_destinations(&s).await;
    let agent = s.bus.agent().unwrap();
    let stage_orders = || {
        agent
            .runs()
            .into_iter()
            .filter(|r| {
                r.params["action"]["step"]
                    .as_str()
                    .is_some_and(|step| step.contains("_stage"))
            })
            .filter(|r| {
                r.params["action"]["step"]
                    .as_str()
                    .unwrap()
                    .starts_with("cleanup")
            })
            .map(|r| {
                (
                    r.node,
                    r.params["action"]["step"].as_str().unwrap().to_owned(),
                    r.params["plan"]["destination"].as_str().unwrap().to_owned(),
                )
            })
            .collect::<Vec<_>>()
    };
    let stages = async || {
        let rows = replicas::pending().await.unwrap();
        rows.into_iter().filter_map(|r| r.stage).collect::<Vec<_>>()
    };
    // The first transfer used an older source, whose stage stays while nothing replaces it.
    assert_eq!(stages().await, []);
    seeded_at(id, &shared(1)).await;
    for node in ["remote", "sabre"] {
        let op = set(&s, id, node, true).await;
        assert_eq!(done(&s, &op).await["status"], "succeeded");
    }
    // Replaced, it goes although its pair is enabled. An unusable receipt keeps the obligation.
    assert_eq!(stages().await, [Stage::LegacySource]);
    assert!(cleanup(&s).await.unwrap());
    assert_eq!(stages().await, [Stage::LegacySource]);
    assert!(!cleanup(&s).await.unwrap());
    let legacy = ("dev".into(), "cleanup_source_stage".into(), "remote".into());
    assert_eq!(stage_orders(), [legacy.clone(), legacy]);

    let disable = set(&s, id, "remote", false).await;
    done(&s, &disable).await;
    assert!(!cleanup(&s).await.unwrap());
    let sent = stage_orders();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[2].1, "cleanup_destination_stage");
    assert_eq!(row(&s, id, "sabre").await["readiness"], "ready");

    // The last destination is disabled during its transfer, which still reads the stage.
    seeded_at(id, &shared(2)).await;
    agent.hold_kind(action::INSTANCE_REPLICA);
    let op = set(&s, id, "sabre", true).await;
    let sending = |r: &crate::bus::fake::Run| {
        r.params["plan"]["generation"] == op["id"]
            && r.params["action"]["step"] == "pull_inner_refresh"
    };
    drive(&s, sending, || agent.runs().iter().any(sending)).await;
    done(&s, &set(&s, id, "sabre", false).await).await;
    assert_eq!(stages().await, []);
    s.bus.release_held();
    assert_eq!(done(&s, &op).await["status"], "failed");
    assert!(stages().await.contains(&Stage::Source));
    assert!(!cleanup(&s).await.unwrap());
    let sent = stage_orders();
    let shared: Vec<_> = sent
        .iter()
        .filter(|(_, step, _)| step == "cleanup_shared_source_stage")
        .collect();
    assert_eq!(shared.len(), 1);
    assert_eq!(shared[0].0, "dev");
    assert!(replicas::pending().await.unwrap().is_empty());
}

/// While an app-dev relocation empties `dev`, a new Instance there is refused and a task copy waits instead of landing
/// on it; once the relocation ends, `dev` takes both again.
#[laravel::test(app = replica_app)]
async fn an_app_dev_relocation_freezes_new_placements_on_its_nodes(app: Application) {
    use orbit_proto::instance::INSTANCE_TASK_CAPACITY_REACHED;

    let s = state(&app).await;
    let (default_id, _) = fixture(&s).await;
    let project = idb::get(default_id).await.unwrap().unwrap().project_id;
    set_task_settings("dev", Some(true), Some(2)).await;
    set_task_settings("remote", Some(false), None).await;
    db::insert_node("elsewhere", "h", &[], Utc::now())
        .await
        .unwrap();
    let relocation = crate::operations::record(
        "elsewhere",
        "node.role_relocate",
        json!({"role": "app-dev", "from": "dev"}),
    )
    .await
    .unwrap();

    let (st, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "feat"}),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "operation.target_busy");
    let err = super::super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(project, "task-frozen"),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, INSTANCE_TASK_CAPACITY_REACHED);

    db::sql("DELETE FROM operations WHERE id = ?1")
        .unwrap()
        .bind(relocation.id.to_string())
        .statement()
        .await
        .unwrap();
    let (st, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "feat"}),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
}

/// What a disabled replica left on a node that was offline is that node's to remove. Another node that takes the name is
/// asked for nothing, and what an enabled replica uses stays through a rename of its source.
#[laravel::test(app=replica_app)]
async fn replica_cleanup_follows_its_node_and_not_its_name(app: Application) {
    use crate::{db::replicas, operations::replicas::cleanup};
    let rename = async |from: &str, to: &str| {
        db::sql("UPDATE nodes SET name = ?2 WHERE name = ?1")
            .unwrap()
            .bind(from)
            .bind(to)
            .update()
            .await
            .unwrap();
    };
    let s = state(&app).await;
    let (id, cluster) = fixture(&s).await;
    idb::set_seed(id, "seed-0000005", "0000005", Utc::now())
        .await
        .unwrap();
    let op = set(&s, id, "remote", true).await;
    assert_eq!(done(&s, &op).await["status"], "succeeded");
    while cleanup(&s).await.unwrap() {}
    assert!(replicas::pending().await.unwrap().is_empty());
    let agent = s.bus.agent().unwrap();
    let sent = agent.runs().len();

    // Renamed, as `orbit-hub hub-rename` does with its own node: every stage is still in use.
    rename("dev", "dev-renamed").await;
    assert!(replicas::pending().await.unwrap().is_empty());
    assert!(!cleanup(&s).await.unwrap());
    assert_eq!(agent.runs().len(), sent);
    rename("dev-renamed", "dev").await;

    s.presence.forget("remote");
    let disable = set(&s, id, "remote", false).await;
    assert_eq!(done(&s, &disable).await["status"], "succeeded");
    assert!(cleanup(&s).await.unwrap());
    let left = replicas::pending().await.unwrap().len();
    assert!(left > 0);
    let sent = agent.runs().len();

    // Under another name it is still asked for all of it.
    rename("remote", "moved").await;
    let named: Vec<_> = replicas::pending()
        .await
        .unwrap()
        .iter()
        .map(|r| (r.plan.source.clone(), r.plan.destination.clone()))
        .collect();
    assert_eq!(named, vec![("dev".to_owned(), "moved".to_owned()); left]);
    rename("moved", "remote").await;

    // Another node takes the name, is online and has the same role.
    clusters::remove_member(cluster, "remote", Utc::now())
        .await
        .unwrap();
    db::sql("DELETE FROM nodes WHERE name='remote'")
        .unwrap()
        .delete()
        .await
        .unwrap();
    db::insert_node("remote", "10.44.0.17", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    crate::presence::test_seen("remote", "0.1.0", Utc::now())
        .await
        .unwrap();
    assert!(s.presence.is_online("remote"));
    cleanup(&s).await.unwrap();
    assert_eq!(agent.runs().len(), sent, "the other node is sent nothing");
    assert_eq!(replicas::pending().await.unwrap().len(), left);
}

/// Both ends of an enabled replica get other names, and other nodes take theirs. The next seed still goes from the one to the
/// other, with what their agents know them and their stages by, and so does the cleanup. The new nodes are asked for nothing.
#[laravel::test(app=replica_app)]
async fn replica_refresh_and_cleanup_follow_both_ends_through_their_renames(app: Application) {
    use crate::{db::replicas, operations::replicas::cleanup};
    use orbit_hub_core::node_rename::Renaming;
    use orbit_proto::replica::Order;
    let s = state(&app).await;
    let (id, _) = fixture(&s).await;
    let agent = s.bus.agent().unwrap();
    let seed = async |version: &str| {
        idb::set_seed(id, &format!("seed-{version}"), version, Utc::now())
            .await
            .unwrap();
    };
    seed("0000005").await;
    let op = set(&s, id, "remote", true).await;
    assert_eq!(done(&s, &op).await["status"], "succeeded");
    while cleanup(&s).await.unwrap() {}

    let mut ends = std::collections::BTreeMap::new();
    for (old, new) in [("dev", "origin"), ("remote", "mirror")] {
        let node = db::node_ids::require(old).await.unwrap();
        ends.insert(new, node.to_string());
        let renaming = Renaming::begin(&s).await;
        db::transaction(async |_| renaming.rename(node, new).await)
            .await
            .unwrap();
        agent.renamed(old, new);
        // Another node, with the same role.
        db::insert_node(old, "10.44.0.17", &["app-dev".into()], Utc::now())
            .await
            .unwrap();
        db::set_role(old, "app-dev", "active", Utc::now())
            .await
            .unwrap();
        db::record_seal_key(old, &agent.seal_key(old))
            .await
            .unwrap();
        crate::presence::test_seen(old, "0.1.0", Utc::now())
            .await
            .unwrap();
        assert_ne!(db::node_ids::require(old).await.unwrap(), node);
    }
    let sent = agent.runs().len();

    seed("2222222").await;
    let op = set(&s, id, "mirror", true).await;
    let refreshed = done(&s, &op).await;
    assert_eq!(refreshed["status"], "succeeded", "{refreshed}");
    assert_eq!(list(&s, id).await[0]["readiness"], "ready");
    let op = set(&s, id, "mirror", false).await;
    assert_eq!(done(&s, &op).await["status"], "succeeded");
    while cleanup(&s).await.unwrap() {}
    assert!(replicas::pending().await.unwrap().is_empty());

    let runs = agent.runs().split_off(sent);
    let mut steps = std::collections::BTreeSet::new();
    for run in runs.iter().filter(|r| r.kind == action::INSTANCE_REPLICA) {
        let own = &ends[run.node.as_str()];
        let order: Order = serde_json::from_value(run.params.clone()).unwrap();
        for end in ends.values() {
            assert_eq!(order.is_for(end), end == own, "{}", run.node);
        }
        assert!(!order.is_for("dev") && !order.is_for("remote"));
        // The labels are the ones on the stages.
        assert_eq!(
            (&*order.plan.source, &*order.plan.destination),
            ("dev", "remote")
        );
        steps.insert(run.params["action"]["step"].as_str().unwrap().to_owned());
    }
    for step in ["probe", "offer", "verify", "remove_root_stage", "cleanup"] {
        assert!(steps.contains(step), "{step}: {steps:?}");
    }
}

/// A node that joined after the labels is on the stages by its identity, which no other node ever has.
#[laravel::test(app=replica_app)]
async fn a_later_node_is_on_its_stages_by_its_identity(app: Application) {
    use crate::db::replicas::{labelled, recorded};
    let s = state(&app).await;
    fixture(&s).await;
    db::insert_node("late", "10.44.0.19", &[], Utc::now())
        .await
        .unwrap();
    let late = db::node_ids::require("late").await.unwrap().to_string();
    let plan = orbit_proto::replica::Plan {
        generation: uuid::Uuid::new_v4(),
        source: "dev".into(),
        destination: "late".into(),
        instance_id: 1,
        snapshot: "seed-abc1234".into(),
        source_ip: "192.168.42.10".parse().unwrap(),
        destination_ip: None,
        port: 8444,
        nested: None,
    };
    let told = labelled(&recorded(&plan).await.unwrap()).await.unwrap();
    assert_eq!((told.source.as_str(), told.destination), ("dev", late));
}
