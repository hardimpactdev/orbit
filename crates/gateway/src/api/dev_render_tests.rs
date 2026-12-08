//! Development units rendered for another projection: how a restart and every wake path render them again.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::crypt::{Cipher, Encrypter};
use orbit_proto::action;
use serde_json::{Value, json};

use super::route_publication_tests::dev_instance_with_route;
use crate::api::tests::{TestState, call, finished, state};
use crate::bus::fake::{Agent, Run};
use crate::db::{self, instances as idb};

/// An active Process `name` of Instance `i` on node `prod` that runs `command`; its unit has no recorded projection,
/// as every unit rendered before projections were recorded.
async fn active_process(i: i64, name: &str, command: Value) -> i64 {
    let now = Utc::now();
    let p = db::processes::insert_process(
        &db::processes::NewProcess {
            node: "prod".into(),
            instance_id: Some(i),
            project_process_id: None,
            name: name.into(),
            runtime: "systemd".into(),
            spec: json!({"command": command}).as_object().unwrap().clone(),
            desired_state: "running".into(),
        },
        now,
    )
    .await
    .unwrap();
    db::processes::set_state(p.id, "active", Some("running"), Some("active"), now)
        .await
        .unwrap();
    p.id
}

fn process_runs(agent: &Agent) -> Vec<Run> {
    agent
        .runs()
        .into_iter()
        .filter(|r| r.kind.starts_with("process."))
        .collect()
}

async fn run_ok(s: &TestState, method: Method, uri: &str) -> Value {
    let (status, res) = call(s, method, uri, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = finished(s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    done
}

/// The agent leaves the `queue` unit unchanged and the `web` unit changed when it renders them.
fn render_answer(kind: &str, params: &Value) -> Result<Value, String> {
    Ok(match kind {
        action::PROCESS_CREATE => {
            json!({"changed": params["name"] == "web", "state": "active"})
        }
        action::PROCESS_RESTART => json!({"state": "active"}),
        _ => json!({}),
    })
}

/// A restart of a stale unit renders it, and restarts it when the render left it unchanged: the agent leaves an
/// unchanged running unit as it is, so a queue worker would keep running old code. A changed unit restarts with its
/// render, and a unit rendered for the current projection only restarts.
#[test]
fn a_stale_restart_always_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(render_answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (i, _) = dev_instance_with_route(&agent).await;
        let queue =
            active_process(i, "queue", json!(["/usr/bin/php", "artisan", "queue:work"])).await;
        let web = active_process(i, "web", json!(["/usr/bin/php", "artisan", "serve"])).await;
        let restart = |id: i64| format!("/api/v1/processes/{id}/restart");

        let kinds = |runs: Vec<Run>| runs.into_iter().map(|r| r.kind).collect::<Vec<_>>();
        run_ok(&s, Method::POST, &restart(queue)).await;
        assert_eq!(
            kinds(process_runs(&agent)),
            [action::PROCESS_CREATE, action::PROCESS_RESTART],
            "an unchanged render still restarts"
        );

        run_ok(&s, Method::POST, &restart(web)).await;
        assert_eq!(
            kinds(process_runs(&agent))[2..],
            [action::PROCESS_CREATE],
            "a changed unit restarts with its render"
        );

        run_ok(&s, Method::POST, &restart(queue)).await;
        let runs = process_runs(&agent);
        assert_eq!(kinds(runs.clone())[3..], [action::PROCESS_RESTART]);
        assert_eq!(runs[3].params["process_id"], queue);
    }));
}

/// An agent that answers every order; an import of a transfer named `fail-*` fails, so the transfer rolls back.
fn wake_answer(kind: &str, params: &Value) -> Result<Value, String> {
    let transfer = params["transfer"].as_str().unwrap_or_default();
    Ok(match kind {
        action::PROCESS_CREATE => json!({"changed": true, "state": "active"}),
        action::INSTANCE_TRANSFER_EXPORT => {
            json!({"transfer": transfer, "sha256": "a".repeat(64), "bytes": 1024})
        }
        action::INSTANCE_TRANSFER_IMPORT if transfer.starts_with("fail") => {
            return Err("instance.transfer_archive_mismatch: not the one sent".into());
        }
        action::INSTANCE_TRANSFER_IMPORT => {
            json!({"container": "instance-1", "address": "10.253.1.20"})
        }
        action::INSTANCE_TRANSFER_RESTORE => {
            json!({"container": "instance-1", "address": "10.253.0.30"})
        }
        action::INSTANCE_CONNECTION_ENVIRONMENT => json!({
            "environment": {"status": "changed"},
            "access": {"changed": true},
            "restarted": [],
        }),
        _ => json!({}),
    })
}

/// Each `process.create` the agent ran since `from`, as `<node>:<process id>:<ORBIT_DEV_SERVER_HOST>`.
fn renders(agent: &Agent, from: usize) -> Vec<String> {
    agent.runs()[from..]
        .iter()
        .filter(|r| r.kind == action::PROCESS_CREATE)
        .map(|r| {
            format!(
                "{}:{}:{}",
                r.node,
                r.params["process_id"],
                r.params["environment"]["ORBIT_DEV_SERVER_HOST"]
                    .as_str()
                    .unwrap_or_default()
            )
        })
        .collect()
}

/// Runs a transfer of Instance `i` from `prod` to `b` named `transfer` to its end.
async fn run_transfer(s: &TestState, i: i64, transfer: &str) -> db::Status {
    use crate::operations::{
        self,
        transfer::{Plan, TRANSFER},
    };
    let plan = Plan {
        instance_id: i,
        source: "prod".into(),
        destination: "b".into(),
        transfer: transfer.into(),
        container: "c1".into(),
        address: "10.253.0.30".into(),
        conn_from: None,
        conn_to: None,
    };
    let op = operations::record("prod", TRANSFER, plan.input())
        .await
        .unwrap();
    operations::run(s, op.clone(), move |st| {
        operations::transfer::transfer(st, plan)
    });
    crate::api::instances::tests::settle(s, &json!({"id": op.id.to_string()})).await;
    db::get_operation(op.id).await.unwrap().unwrap().status
}

/// Every path that wakes a development Instance renders its stale units again before it records the Instance awake:
/// `ensure_awake` (setup, rename with a branch, deploy and a clone's candidate), a transfer on the destination, and a
/// rolled-back transfer on the source.
#[test]
fn every_wake_path_renders_stale_units() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(wake_answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (i, _) = dev_instance_with_route(&agent).await;
        let now = Utc::now();
        idb::set_container(i, "c1", "10.253.0.30", "main", "abc1234", now)
            .await
            .unwrap();
        db::insert_node("b", "10.0.0.8", &["app-dev".into()], now)
            .await
            .unwrap();
        db::set_role("b", "app-dev", "active", now).await.unwrap();
        db::record_seal_key("b", &agent.seal_key("b"))
            .await
            .unwrap();
        db::record_heartbeat("b", "0.1.0", now).await.unwrap();
        let queue =
            active_process(i, "queue", json!(["/usr/bin/php", "artisan", "queue:work"])).await;
        let stale = async || {
            db::processes::set_rendered_projection(queue, None)
                .await
                .unwrap();
            idb::set_power(i, idb::power::ASLEEP, Utc::now())
                .await
                .unwrap();
            agent.runs().len()
        };
        let power = async || idb::get(i).await.unwrap().unwrap().power;

        let from = stale().await;
        let asleep = idb::get(i).await.unwrap().unwrap();
        crate::operations::power::ensure_awake(&s, &asleep, Some("setup-wake"))
            .await
            .unwrap();
        assert_eq!(renders(&agent, from), [format!("prod:{queue}:shop.orbit")]);
        assert_eq!(power().await, idb::power::AWAKE);

        let from = stale().await;
        assert_eq!(run_transfer(&s, i, "fail-0001").await, db::Status::Failed);
        assert_eq!(
            renders(&agent, from),
            [format!("prod:{queue}:shop.orbit")],
            "a rolled-back transfer renders on the source"
        );
        assert_eq!(power().await, idb::power::AWAKE);

        let from = stale().await;
        assert_eq!(
            run_transfer(&s, i, "move-0001").await,
            db::Status::Succeeded
        );
        assert_eq!(
            renders(&agent, from),
            [format!("b:{queue}:shop.orbit")],
            "a transfer renders on the destination"
        );
        assert_eq!(power().await, idb::power::AWAKE);
    }));
}

/// A render that fails after the container woke leaves the Instance recorded asleep, so the next visit wakes it and
/// renders again instead of reaching the stale unit.
#[test]
fn a_failed_render_leaves_the_instance_asleep() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|kind, _| match kind {
        action::PROCESS_CREATE => Err("process.start_failed: the unit did not start".into()),
        _ => Ok(json!({})),
    });
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (i, _) = dev_instance_with_route(&agent).await;
        active_process(i, "queue", json!(["/usr/bin/php", "artisan", "queue:work"])).await;
        idb::set_power(i, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();

        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{i}/wake"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(
            idb::get(i).await.unwrap().unwrap().power,
            idb::power::ASLEEP
        );
        // The wake held the asleep marker and nothing released it: Caddy still sends a visit to the wake handler.
        assert_eq!(wakes(&agent), [json!(true)]);

        let asleep = idb::get(i).await.unwrap().unwrap();
        crate::operations::power::ensure_awake(&s, &asleep, Some("deploy-wake"))
            .await
            .unwrap_err();
        assert_eq!(
            idb::get(i).await.unwrap().unwrap().power,
            idb::power::ASLEEP
        );
    }));
}

/// A preset row planned before the projection rendered with the unit stored the old domain's `DEV_SERVER_ORIGIN` and
/// `VITE_APP_URL`, which won over the projection for good. The migration removes them, and the next restart renders
/// the unit with the Instance's current domain.
#[test]
fn a_stored_projection_is_removed_and_the_unit_renders_with_the_current_domain() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(render_answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (i, _) = dev_instance_with_route(&agent).await;
        let now = Utc::now();
        let command = json!([
            "/srv/app/node_modules/.bin/vite",
            "--host=0.0.0.0",
            "--port=5173",
            "--strictPort",
            "--base=/__orbit/vite/"
        ]);
        db::projects::save_project_process(
            &db::projects::ProjectProcess {
                id: "pp-vite".into(),
                project_id: idb::get(i).await.unwrap().unwrap().project_id,
                name: "vite".into(),
                environments: vec!["development".into()],
                spec: json!({"runtime": "systemd", "preset": "vite", "preset_version": 1,
                             "command": ["vite", "--host=0.0.0.0", "--port=5173", "--strictPort"],
                             "environment": {"APP_NAME": "shop"}})
                .as_object()
                .unwrap()
                .clone(),
            },
            now,
        )
        .await
        .unwrap();
        let vite = db::processes::insert_process(
            &db::processes::NewProcess {
                node: "prod".into(),
                instance_id: Some(i),
                project_process_id: Some("pp-vite".into()),
                name: "vite".into(),
                runtime: "systemd".into(),
                spec: json!({"command": command, "preset": "vite", "preset_version": 1,
                "environment": {
                    "APP_NAME": "shop",
                    "DEV_SERVER_ORIGIN": "https://old.orbit/__orbit/vite",
                    "VITE_APP_URL": "https://old.orbit",
                    "ORBIT_DEV_SERVER_HOST": "old.orbit",
                }})
                .as_object()
                .unwrap()
                .clone(),
                desired_state: "running".into(),
            },
            now,
        )
        .await
        .unwrap()
        .id;
        db::processes::set_state(vite, "active", Some("running"), Some("active"), now)
            .await
            .unwrap();
        let restart = format!("/api/v1/processes/{vite}/restart");
        let last_render = || {
            agent
                .runs()
                .into_iter()
                .rfind(|r| r.kind == action::PROCESS_CREATE)
                .unwrap()
                .params["environment"]
                .clone()
        };

        // The stored origin wins over the projection, and a render leaves the unit current: nothing repairs it.
        run_ok(&s, Method::POST, &restart).await;
        assert_eq!(
            last_render()["DEV_SERVER_ORIGIN"],
            "https://old.orbit/__orbit/vite"
        );
        assert_eq!(last_render()["ORBIT_DEV_SERVER_HOST"], "shop.orbit");

        let changed = laravel::db::transaction(async |tx| {
            db::processes::remove_stored_projections_tx(tx).await
        })
        .await
        .unwrap();
        assert_eq!(changed, 1);
        let stored = db::processes::get_process(vite).await.unwrap().unwrap();
        assert_eq!(stored.spec["environment"], json!({"APP_NAME": "shop"}));

        let renders = agent.runs().len();
        run_ok(&s, Method::POST, &restart).await;
        assert!(
            agent.runs()[renders..]
                .iter()
                .any(|r| r.kind == action::PROCESS_CREATE),
            "the cleaned unit renders again"
        );
        let env = last_render();
        assert_eq!(env["DEV_SERVER_ORIGIN"], "https://shop.orbit/__orbit/vite");
        assert_eq!(env["VITE_APP_URL"], "https://shop.orbit");
        assert_eq!(env["APP_NAME"], "shop");
    }));
}

/// Each `instance.wake` the agent ran, as its `hold_marker` param.
fn wakes(agent: &Agent) -> Vec<Value> {
    agent
        .runs()
        .iter()
        .filter(|r| r.kind == action::INSTANCE_WAKE)
        .map(|r| r.params["hold_marker"].clone())
        .collect()
}

/// A wake keeps the asleep marker until the stale units rendered: the first wake holds it, the render follows, and a
/// second wake of the running container checks the web and releases visitors.
#[test]
fn a_wake_holds_the_marker_until_the_units_render() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(render_answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (i, _) = dev_instance_with_route(&agent).await;
        active_process(i, "queue", json!(["/usr/bin/php", "artisan", "queue:work"])).await;
        idb::set_power(i, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        let from = agent.runs().len();

        run_ok(&s, Method::POST, &format!("/api/v1/instances/{i}/wake")).await;
        let order: Vec<(String, Value)> = agent.runs()[from..]
            .iter()
            .filter(|r| r.kind == action::INSTANCE_WAKE || r.kind == action::PROCESS_CREATE)
            .map(|r| (r.kind.clone(), r.params["hold_marker"].clone()))
            .collect();
        assert_eq!(
            order,
            [
                (action::INSTANCE_WAKE.to_owned(), json!(true)),
                (action::PROCESS_CREATE.to_owned(), Value::Null),
                (action::INSTANCE_WAKE.to_owned(), Value::Null),
            ]
        );
        assert_eq!(idb::get(i).await.unwrap().unwrap().power, idb::power::AWAKE);
    }));
}

/// A Gateway upgraded before its agents still wakes an Instance on a node that runs the agent from before `hold_marker`
/// and `address`: that agent refuses an unknown field, so the wake goes as it knows it, and the stale units render
/// after it. Every path that wakes first (here a sleep, then a deploy's wake) works the same.
#[test]
fn a_wake_succeeds_against_an_old_agent() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(render_answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (i, _) = dev_instance_with_route(&agent).await;
        idb::set_container(i, "c1", "10.253.0.30", "main", "abc1234", Utc::now())
            .await
            .unwrap();
        active_process(i, "queue", json!(["/usr/bin/php", "artisan", "queue:work"])).await;
        agent.as_old_agent();
        idb::set_power(i, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        let from = agent.runs().len();

        run_ok(&s, Method::POST, &format!("/api/v1/instances/{i}/wake")).await;
        let order: Vec<String> = agent.runs()[from..]
            .iter()
            .filter(|r| r.kind == action::INSTANCE_WAKE || r.kind == action::PROCESS_CREATE)
            .map(|r| r.kind.clone())
            .collect();
        assert_eq!(order, [action::INSTANCE_WAKE, action::PROCESS_CREATE]);
        assert_eq!(idb::get(i).await.unwrap().unwrap().power, idb::power::AWAKE);

        run_ok(&s, Method::POST, &format!("/api/v1/instances/{i}/sleep")).await;
        assert_eq!(
            idb::get(i).await.unwrap().unwrap().power,
            idb::power::ASLEEP
        );
        let asleep = idb::get(i).await.unwrap().unwrap();
        crate::operations::power::ensure_awake(&s, &asleep, Some("deploy-wake"))
            .await
            .unwrap();
        assert_eq!(idb::get(i).await.unwrap().unwrap().power, idb::power::AWAKE);
        for run in &agent.runs()[from..] {
            assert_eq!(
                crate::bus::fake::old_agent::refusal(&run.kind, &run.params),
                None,
                "{}",
                run.kind
            );
        }
    }));
}

/// Fails the next `route.caddy_converge` once armed, so a transfer rolls back after its forward render.
static FAIL_NEXT_CONVERGE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn late_failure_answer(kind: &str, params: &Value) -> Result<Value, String> {
    if kind == action::ROUTE_CADDY_CONVERGE
        && FAIL_NEXT_CONVERGE.swap(false, std::sync::atomic::Ordering::SeqCst)
    {
        return Err("route.caddy_converge_failed: the node refused".into());
    }
    wake_answer(kind, params)
}

/// A transfer that rolls back after its forward render recorded the units current for the destination renders them
/// again on the source: what the source's units were rendered with is no longer known.
#[test]
fn a_transfer_rolled_back_after_its_render_renders_on_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(late_failure_answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (i, _) = dev_instance_with_route(&agent).await;
        let now = Utc::now();
        idb::set_container(i, "c1", "10.253.0.30", "main", "abc1234", now)
            .await
            .unwrap();
        db::insert_node("b", "10.0.0.8", &["app-dev".into()], now)
            .await
            .unwrap();
        db::set_role("b", "app-dev", "active", now).await.unwrap();
        db::record_seal_key("b", &agent.seal_key("b"))
            .await
            .unwrap();
        db::record_heartbeat("b", "0.1.0", now).await.unwrap();
        let queue =
            active_process(i, "queue", json!(["/usr/bin/php", "artisan", "queue:work"])).await;
        db::processes::set_rendered_projection(queue, None)
            .await
            .unwrap();
        let from = agent.runs().len();

        FAIL_NEXT_CONVERGE.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(run_transfer(&s, i, "late-0001").await, db::Status::Failed);
        assert_eq!(
            renders(&agent, from),
            [
                format!("b:{queue}:shop.orbit"),
                format!("prod:{queue}:shop.orbit")
            ],
            "the destination renders, then the rollback renders on the source"
        );
        let back = idb::get(i).await.unwrap().unwrap();
        assert_eq!(
            (back.node.as_str(), back.power.as_str()),
            ("prod", idb::power::AWAKE)
        );
    }));
}
