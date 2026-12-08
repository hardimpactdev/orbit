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
use crate::db;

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
