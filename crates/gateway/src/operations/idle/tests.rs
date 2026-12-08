use chrono::Duration as Span;
use laravel::Application;
use orbit_proto::action;
use serde_json::json;

use super::*;
use crate::api::instances::tests::instance_on;
use crate::bus::{Bus, fake::Agent};

fn instance(power: &str) -> Instance {
    Instance {
        id: 7,
        project_id: 1,
        node: "dev".into(),
        name: "default".into(),
        branch: None,
        root: None,
        domain: None,
        status: idb::status::ACTIVE.into(),
        container: Some("instance-7".into()),
        address: None,
        starting_commit: None,
        source_instance_id: None,
        seed_snapshot: None,
        seed_commit: None,
        environment: serde_json::Map::new(),
        created_at: Utc::now(),
        updated_at: Utc::now(),
        kind: "development".into(),
        candidate_instance_id: None,
        release_live: None,
        release_old: None,
        release_artifact: None,
        deployment_branch: None,
        shared_paths: None,
        auto_deploy: idb::AutoDeploy::default(),
        power: power.into(),
    }
}

fn on() -> Settings {
    Settings {
        enabled: true,
        ..Settings::default()
    }
}

#[test]
fn only_a_whole_idle_window_without_a_visit_or_an_operation_sleeps() {
    let now = Utc::now();
    let i = instance(idb::power::AWAKE);
    let old = (now - Span::seconds(3601)).timestamp();
    let idle = Evidence {
        last_visit: Some(old),
        ..Evidence::default()
    };
    assert_eq!(decide(&i, &on(), now, &idle), Decision::Sleep);
    // The switch is off unless set.
    assert_eq!(
        decide(&i, &Settings::default(), now, &idle),
        Decision::Skip("off")
    );
    let visited = Evidence {
        last_visit: Some((now - Span::seconds(3599)).timestamp()),
        ..idle
    };
    assert_eq!(
        decide(&i, &on(), now, &visited),
        Decision::Skip("http_active")
    );
    let woken = Evidence {
        last_operation: Some(now - Span::minutes(5)),
        ..idle
    };
    assert_eq!(
        decide(&i, &on(), now, &woken),
        Decision::Skip("operation_recent")
    );
    let busy = Evidence { busy: true, ..idle };
    assert_eq!(decide(&i, &on(), now, &busy), Decision::Skip("busy"));
    let no_site = Evidence::default();
    assert_eq!(decide(&i, &on(), now, &no_site), Decision::Skip("no_site"));
    let never = Settings {
        never_sleep: vec![7],
        ..on()
    };
    assert_eq!(
        decide(&i, &never, now, &idle),
        Decision::Skip("never_sleep")
    );
    assert_eq!(
        decide(&instance(idb::power::ASLEEP), &on(), now, &idle),
        Decision::Skip("asleep")
    );
    let mut prod = instance(idb::power::AWAKE);
    prod.kind = idb::kind::PRODUCTION.into();
    assert_eq!(
        decide(&prod, &on(), now, &idle),
        Decision::Skip("not_development")
    );
}

#[test]
fn the_settings_keep_orbits_defaults() {
    let none = |_: &str| None;
    let defaults = Settings::from_env(none).unwrap();
    assert_eq!(defaults, Settings::default());
    assert!(!defaults.enabled);
    assert_eq!(defaults.idle_seconds, 3600);
    assert_eq!(defaults.sweep, Duration::from_secs(600));
    let env = |name: &str| {
        match name {
            "ORBIT_HIBERNATION_CONTAINER_SLEEP" => Some("true"),
            "ORBIT_HIBERNATION_IDLE_SECONDS" => Some("120"),
            "ORBIT_HIBERNATION_SWEEP_SECONDS" => Some("60"),
            "ORBIT_HIBERNATION_CONTAINER_NEVER_SLEEP" => Some("2454, 12"),
            _ => None,
        }
        .map(Into::into)
    };
    let set = Settings::from_env(env).unwrap();
    assert!(set.enabled);
    assert_eq!(set.idle_seconds, 120);
    assert_eq!(set.sweep, Duration::from_secs(60));
    assert_eq!(set.never_sleep, [2454, 12]);
    for (name, bad) in [
        ("ORBIT_HIBERNATION_CONTAINER_SLEEP", "yes"),
        ("ORBIT_HIBERNATION_SWEEP_SECONDS", "59"),
        ("ORBIT_HIBERNATION_IDLE_SECONDS", "0"),
        ("ORBIT_HIBERNATION_CONTAINER_NEVER_SLEEP", "a"),
    ] {
        let one = |n: &str| (n == name).then(|| bad.to_owned());
        assert!(Settings::from_env(one).is_err(), "{name}={bad}");
    }
}

/// The node's answer: Instances 1 and 3 were last visited two hours ago, 2 and 4 a minute ago; 3 sleeps on the node.
fn idle_agent_app() -> Application {
    crate::app::testing_with(|s| {
        s.hibernation = std::sync::Arc::new(on());
        let agent = Agent::new(|kind, params| match kind {
            orbit_proto::rpc::kind::INSTANCE_ACTIVITY => {
                let now = Utc::now().timestamp();
                let ids: Vec<u64> = serde_json::from_value(params["instance_ids"].clone()).unwrap();
                let visits: serde_json::Map<_, _> = ids
                    .iter()
                    .map(|id| {
                        let at = if *id == ids[1] || *id == ids[3] {
                            now - 60
                        } else {
                            now - 7200
                        };
                        (id.to_string(), json!(at))
                    })
                    .collect();
                Ok(json!({"last_visit": visits, "sleeping": [ids[2]]}))
            }
            action::INSTANCE_SLEEP => Ok(json!({"sleep": "frozen"})),
            _ => Ok(json!({})),
        });
        s.bus = std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

#[laravel::test(app = idle_agent_app)]
async fn a_run_follows_the_nodes_sleeping_set_and_sleeps_the_idle_instance(app: Application) {
    let s = crate::api::tests::state(&app).await;
    db::insert_node("dev", "10.9.0.5", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    db::record_seal_key("dev", &s.bus.agent().unwrap().seal_key("dev"))
        .await
        .unwrap();
    crate::presence::test_seen("dev", "0.1.0", Utc::now())
        .await
        .unwrap();
    let mut ids = Vec::new();
    for slug in ["shop", "blog", "docs", "wiki"] {
        let id = instance_on("dev", slug, "laravel-app", "active").await;
        idb::set_container(
            id,
            &format!("instance-{id}"),
            "10.253.0.9",
            "main",
            "abc",
            Utc::now(),
        )
        .await
        .unwrap();
        ids.push(id);
    }
    // A visit woke the fourth on its node, and the notice was lost.
    idb::set_power(ids[3], idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();

    let decisions: BTreeMap<i64, Decision> = sweep(&s, Utc::now()).await.into_iter().collect();
    assert_eq!(decisions[&ids[0]], Decision::Sleep);
    assert_eq!(decisions[&ids[1]], Decision::Skip("http_active"));
    // The node keeps the third asleep: the record follows, and nothing starts.
    assert_eq!(decisions[&ids[2]], Decision::Skip("asleep"));
    assert_eq!(
        idb::get(ids[2]).await.unwrap().unwrap().power,
        idb::power::ASLEEP
    );
    assert_eq!(
        idb::get(ids[3]).await.unwrap().unwrap().power,
        idb::power::AWAKE
    );

    // The idle one gets one instance.sleep Operation, as instance:sleep starts it.
    let sleeps = db::list_operations(
        &db::OperationFilter {
            kind: Some(power::SLEEP),
            ..db::OperationFilter::default()
        },
        10,
    )
    .await
    .unwrap();
    assert_eq!(sleeps.len(), 1);
    let sleep = db::get_operation(sleeps[0].1.id).await.unwrap().unwrap();
    assert_eq!(sleep.input, json!({"instance_id": ids[0]}));
}
