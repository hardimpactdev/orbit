use super::*;
use crate::{api::tests::finished, db::clusters};
use orbit_proto::action;

fn replica_app() -> Application {
    crate::app::testing_with(|s| {
        s.hooks.refresh_replicas = Some(crate::api::instances::replicas::refresh);
        let fail_retire = std::sync::atomic::AtomicBool::new(true);
        let agent = crate::bus::fake::Agent::new(move |kind, p| {
            let mut identity = json!({"container":"c".repeat(64),"inner":null});
            if p["plan"]["nested"].is_object() {
                identity["inner"] = json!("a".repeat(64));
            }
            Ok(match kind {
                action::INSTANCE_REPLICA => match p["action"]["step"].as_str().unwrap() {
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
                    "probe" => json!("192.168.42.11"),
                    "inspect" => identity,
                    "offer" => json!({"sealed":"fixture","operation":"fixture"}),
                    "verify" if p["plan"]["destination"] == "broken" => {
                        identity["inner"] = Value::Null;
                        json!({"generation":p["plan"]["generation"],"identity":identity})
                    }
                    "verify" => json!({"generation":p["plan"]["generation"],"identity":identity}),
                    "pull"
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
                action::INSTANCE_CREATE if p["instance_name"] == "damaged" => {
                    return Err(orbit_proto::ActionError::coded(
                        "instance.replica_invalid",
                        "snapshot changed",
                    ));
                }
                action::INSTANCE_CREATE => {
                    json!({"container":format!("instance-{}",p["instance_id"]),"address":"10.253.0.32","branch":"feature",
                    "commit":"abc1234","conn":{"environment_id":format!("env-{}",p["instance_id"])},"started":[]})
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
    assert_eq!(done(&s, &disable).await["status"], "succeeded");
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

#[laravel::test(app=replica_app)]
async fn replica_completion_cannot_publish_across_a_retake_or_disable(app: Application) {
    let s = state(&app).await;
    let (id, _) = fixture(&s).await;
    let agent = s.bus.agent().unwrap();
    for (nth, change) in [(4, "retake"), (7, "commit"), (7, "disable")] {
        let sent = agent
            .runs()
            .iter()
            .filter(|r| r.kind == action::INSTANCE_REPLICA)
            .count();
        agent.hold_nth_kind(action::INSTANCE_REPLICA, sent + nth);
        let op = set(&s, id, "remote", true).await;
        agent.wait_for_held_receipt().await;
        assert_eq!(set(&s, id, "remote", true).await["id"], op["id"]);
        if change == "commit" {
            idb::set_seed(id, "seed-def5678", "def5678", Utc::now())
                .await
                .unwrap();
        } else if change == "disable" {
            set(&s, id, "remote", false).await;
        } else {
            idb::set_seed(id, "seed-abc1234", "abc1234", Utc::now())
                .await
                .unwrap();
        }
        s.bus.release_held();
        let result = done(&s, &op).await;
        assert_eq!(result["status"], "failed", "{result}");
        assert_eq!(
            code(&create(&s, feature("remote")).await.1),
            "instance.default_elsewhere"
        );
    }
    assert_eq!(list(&s, id).await[0]["readiness"], "disabled");
}

#[laravel::test(app=replica_app)]
async fn replica_deployment_refresh_is_independent_of_each_destination(app: Application) {
    let s = state(&app).await;
    let (id, _) = fixture(&s).await;
    for node in ["broken", "remote"] {
        done(&s, &set(&s, id, node, true).await).await;
    }
    let old = list(&s, id).await;
    let agent = s.bus.agent().unwrap();
    agent.hold_kind(action::INSTANCE_REPLICA);
    let (st, body) = call(&s, Method::POST, &format!("{I}/{id}/deploy"), None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let deployed = done(&s, &body["data"]).await;
    assert_eq!(deployed["status"], "succeeded", "{deployed}");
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
        .filter(|r| r.node == "remote" && r.params["action"]["step"] == "pull")
        .map(|r| &r.params["action"]["part"])
        .collect();
    assert_eq!(parts, ["container", "inner"]);
    let order = runs
        .iter()
        .find(|r| r.kind == action::INSTANCE_CREATE)
        .unwrap();
    assert_eq!(order.params["nested"], json!(fleet));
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
    // operation until Gateway startup marks it interrupted.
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
