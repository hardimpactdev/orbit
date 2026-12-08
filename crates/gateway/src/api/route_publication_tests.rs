//! Route publication against an agent that answers every order: which Routes a node's converge sends.

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use futures::future::join_all;
use laravel::crypt::{Cipher, Encrypter};
use orbit_proto::action;
use serde_json::{Value, json};

use crate::api::tests::{call, finished, state};
use crate::bus::fake::Agent;
use crate::db::{self, instances as idb, routes as rdb};

fn answer(_: &str, _: &Value) -> Result<Value, String> {
    Ok(json!({}))
}

pub(super) async fn route(domain: &str, instance_id: Option<i64>, status: &str) -> i64 {
    let id = rdb::insert(
        &rdb::NewRoute {
            domain: domain.into(),
            publication: "private".into(),
            node: "prod".into(),
            instance_id,
            web_root: None,
            upstream: instance_id.is_none().then(|| "http://10.0.0.9:8080".into()),
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    rdb::set_status(id, status, Utc::now()).await.unwrap();
    id
}

/// While instance:clone runs, its production Instance is `creating` and its Route `pending`, and the node has no
/// `upstream.caddy` for it yet. Every other converge on the node leaves that Route out and serves the rest.
#[test]
fn a_cloning_production_route_stays_off_other_converges() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let now = Utc::now();
        db::insert_node("prod", "10.0.0.7", &[], now).await.unwrap();
        db::set_role("prod", "app-prod", "active", now)
            .await
            .unwrap();
        db::record_seal_key("prod", &agent.seal_key("prod"))
            .await
            .unwrap();
        db::record_heartbeat("prod", "0.1.0", now).await.unwrap();
        let i =
            crate::api::instances::tests::instance_on("prod", "shop", "laravel-app", "creating")
                .await;
        idb::set_production(i, i, "main", "abc1234", now)
            .await
            .unwrap();
        let cloning = route("shop.orbit", Some(i), "pending").await;
        let docs = route("docs.orbit", None, "active").await;

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes/converge",
            Some(json!({"node": "prod"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let runs = agent.runs();
        let sent: Vec<_> = runs
            .iter()
            .filter(|r| r.kind == action::ROUTE_CADDY_CONVERGE)
            .collect();
        assert_eq!(sent.len(), 1);
        let ids: Vec<_> = sent[0].params["sites"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, vec![docs]);
        assert_eq!(rdb::get(cloning).await.unwrap().unwrap().status, "pending");
    }));
}

fn failing_env_write(kind: &str, _: &Value) -> Result<Value, String> {
    if kind == action::INSTANCE_SYNC_ENVIRONMENT {
        return Err("instance.environment_write_failed: disk full".into());
    }
    Ok(json!({}))
}

/// An active, awake development Instance on node `prod` whose own Route serves `shop.orbit`.
pub(super) async fn dev_instance_with_route(agent: &Agent) -> (i64, i64) {
    let now = Utc::now();
    db::insert_node("prod", "10.0.0.7", &[], now).await.unwrap();
    db::set_role("prod", "app-dev", "active", now)
        .await
        .unwrap();
    db::record_seal_key("prod", &agent.seal_key("prod"))
        .await
        .unwrap();
    db::record_heartbeat("prod", "0.1.0", now).await.unwrap();
    let i =
        crate::api::instances::tests::instance_on("prod", "shop", "laravel-app", "active").await;
    idb::set_power(i, idb::power::AWAKE, now).await.unwrap();
    idb::rename(i, None, Some("shop.orbit"), now).await.unwrap();
    idb::put_environment(i, "APP_URL", &json!("https://shop.orbit"))
        .await
        .unwrap();
    (i, route("shop.orbit", Some(i), "active").await)
}

fn app_url(i: &idb::Instance) -> &Value {
    &i.environment["APP_URL"]
}

/// A new domain becomes the Instance's APP_URL: stored, and written to its `.env` after Caddy serves the new name.
#[test]
fn a_domain_change_writes_the_new_app_url() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (i, r) = dev_instance_with_route(&agent).await;
        let uri = format!("/api/v1/routes/{r}");
        let (status, res) = call(
            &s,
            Method::PATCH,
            &uri,
            Some(json!({"domain": "store.orbit"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["app_url_written"], true, "{done}");

        let kinds: Vec<_> = agent.runs().iter().map(|r| r.kind.clone()).collect();
        assert_eq!(
            kinds,
            [
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT
            ]
        );
        let sync = &agent.runs()[1];
        assert_eq!(
            sync.params["set"],
            json!([{"key": "APP_URL", "value": "https://store.orbit"}])
        );
        let instance = idb::get(i).await.unwrap().unwrap();
        assert_eq!(app_url(&instance), "https://store.orbit");
        assert_eq!(instance.domain.as_deref(), Some("store.orbit"));

        // Only a new domain changes APP_URL: a publication change writes nothing to the Instance.
        let (status, res) = call(
            &s,
            Method::PATCH,
            &uri,
            Some(json!({"publication": "public"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["app_url_written"], Value::Null);
        assert_eq!(agent.runs().len(), 3);
    }));
}

/// instance:rename of a domain goes through route:update, so it refuses an own Route that is not active, as
/// route:update does, and leaves the Instance, its Route and its `.env` as they were.
#[test]
fn a_rename_refuses_an_own_route_that_is_not_active() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (i, r) = dev_instance_with_route(&agent).await;
        for status in ["failed", "pending"] {
            rdb::set_status(r, status, Utc::now()).await.unwrap();
            let (code, res) = call(
                &s,
                Method::POST,
                &format!("/api/v1/instances/{i}/rename"),
                Some(json!({"domain": "store.orbit"})),
            )
            .await;
            assert_eq!(code, StatusCode::CONFLICT, "{status}: {res}");
            assert_eq!(res["error"]["code"], "route.target_conflict", "{status}");
        }
        let inst = idb::get(i).await.unwrap().unwrap();
        assert_eq!(inst.domain.as_deref(), Some("shop.orbit"));
        assert_eq!(app_url(&inst), "https://shop.orbit");
        assert_eq!(rdb::get(r).await.unwrap().unwrap().domain, "shop.orbit");
        assert!(agent.runs().is_empty(), "nothing reaches the node");
    }));
}

/// A domain change while the Instance sleeps renders nothing; its wake renders again every active unit rendered for
/// the old domain, non-preset Processes included, and a failed Process renders again on its next start.
#[test]
fn a_wake_or_start_renders_units_left_stale_by_a_domain_change_while_asleep() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|kind, _| {
        Ok(match kind {
            action::PROCESS_CREATE | action::PROCESS_START => json!({"state": "active"}),
            _ => json!({}),
        })
    });
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (i, r) = dev_instance_with_route(&agent).await;
        let now = Utc::now();
        idb::set_container(i, "c1", "10.253.0.30", "main", "abc1234", now)
            .await
            .unwrap();
        let mut ids = Vec::new();
        for (name, spec, status) in [
            (
                "vp-dev",
                json!({"command": ["vp", "dev", "--host=0.0.0.0", "--port=5173", "--strictPort",
                                   "--base=/__orbit/vite/"],
                       "preset": "vp-dev", "preset_version": 1}),
                "active",
            ),
            (
                "queue",
                json!({"command": ["/usr/bin/php", "artisan", "queue:work"]}),
                "active",
            ),
            (
                "horizon",
                json!({"command": ["/usr/bin/php", "artisan", "horizon"]}),
                "failed",
            ),
        ] {
            let p = db::processes::insert_process(
                &db::processes::NewProcess {
                    node: "prod".into(),
                    instance_id: Some(i),
                    project_process_id: None,
                    name: name.into(),
                    runtime: "systemd".into(),
                    spec: spec.as_object().unwrap().clone(),
                    desired_state: "running".into(),
                },
                now,
            )
            .await
            .unwrap();
            db::processes::set_state(p.id, status, Some("running"), None, now)
                .await
                .unwrap();
            ids.push(p.id);
        }
        idb::set_power(i, idb::power::ASLEEP, now).await.unwrap();

        let creates = || {
            agent
                .runs()
                .into_iter()
                .filter(|r| r.kind == action::PROCESS_CREATE)
                .collect::<Vec<_>>()
        };
        let (status, res) = call(
            &s,
            Method::PATCH,
            &format!("/api/v1/routes/{r}"),
            Some(json!({"domain": "store.orbit"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(creates().is_empty(), "a sleeping Instance renders nothing");

        let wake = async || {
            let (status, res) = call(
                &s,
                Method::POST,
                &format!("/api/v1/instances/{i}/wake"),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{done}");
        };
        wake().await;
        let rendered = creates();
        let mut rendered_ids: Vec<_> = rendered
            .iter()
            .map(|r| r.params["process_id"].as_i64().unwrap())
            .collect();
        rendered_ids.sort();
        assert_eq!(rendered_ids, ids[..2], "the wake renders both active units");
        for r in &rendered {
            assert_eq!(r.params["start"], true);
            assert_eq!(
                r.params["environment"]["ORBIT_DEV_SERVER_HOST"], "store.orbit",
                "{}",
                r.params
            );
        }
        let vp = rendered
            .iter()
            .find(|r| r.params["process_id"] == ids[0])
            .unwrap();
        assert_eq!(
            vp.params["environment"]["__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS"],
            "store.orbit"
        );

        // A second wake finds nothing stale.
        idb::set_power(i, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        wake().await;
        assert_eq!(creates().len(), 2);

        // The failed Process renders on its next start, then a later start only starts it.
        for expected in [action::PROCESS_CREATE, action::PROCESS_START] {
            let (status, res) = call(
                &s,
                Method::POST,
                &format!("/api/v1/processes/{}/start", ids[2]),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{done}");
            let last = agent.runs().last().unwrap().clone();
            assert_eq!(last.kind, expected);
            assert_eq!(last.params["process_id"], ids[2]);
            if expected == action::PROCESS_CREATE {
                assert_eq!(
                    last.params["environment"]["ORBIT_DEV_SERVER_HOST"],
                    "store.orbit"
                );
            }
        }
    }));
}

/// A dev-server preset that enters or leaves `running` re-routes `/__orbit/vite`: a start of a preset that failed at
/// create publishes the dev server, a stop withdraws it, and the next start publishes it again.
#[test]
fn start_and_stop_of_a_dev_server_preset_reroute_the_dev_server() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|kind, _| {
        Ok(match kind {
            action::PROCESS_CREATE | action::PROCESS_START => json!({"state": "active"}),
            action::PROCESS_STOP => json!({"state": "inactive"}),
            _ => json!({}),
        })
    });
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (i, _) = dev_instance_with_route(&agent).await;
        let now = Utc::now();
        idb::set_container(i, "c1", "10.253.0.30", "main", "abc1234", now)
            .await
            .unwrap();
        // The preset failed at create, so the Route was published without the dev server.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes/converge",
            Some(json!({"node": "prod"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        finished(&s, res["data"]["id"].as_str().unwrap()).await;
        let vp = db::processes::insert_process(
            &db::processes::NewProcess {
                node: "prod".into(),
                instance_id: Some(i),
                project_process_id: None,
                name: "vp-dev".into(),
                runtime: "systemd".into(),
                spec:
                    json!({"command": ["vp", "dev", "--host=0.0.0.0", "--port=5173", "--strictPort",
                                         "--base=/__orbit/vite/"],
                             "preset": "vp-dev", "preset_version": 1})
                    .as_object()
                    .unwrap()
                    .clone(),
                desired_state: "running".into(),
            },
            now,
        )
        .await
        .unwrap();
        db::processes::set_state(vp.id, "failed", None, None, now)
            .await
            .unwrap();

        let last_vite = || {
            let converge = agent
                .runs()
                .into_iter()
                .rfind(|r| r.kind == action::ROUTE_CADDY_CONVERGE)
                .expect("a converge");
            converge.params["sites"][0].get("vite_upstream").cloned()
        };
        let converges = || {
            agent
                .runs()
                .iter()
                .filter(|r| r.kind == action::ROUTE_CADDY_CONVERGE)
                .count()
        };
        assert_eq!(last_vite(), None);
        for (verb, vite) in [
            ("start", Some(json!("http://10.253.0.30:5173"))),
            ("stop", None),
            ("start", Some(json!("http://10.253.0.30:5173"))),
        ] {
            let before = converges();
            let (status, res) = call(
                &s,
                Method::POST,
                &format!("/api/v1/processes/{}/{verb}", vp.id),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{verb}: {done}");
            assert_eq!(converges(), before + 1, "{verb} converges the node");
            assert_eq!(last_vite(), vite, "{verb}");
        }
        // A restart of a running dev server changes nothing Caddy serves.
        let before = converges();
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/processes/{}/restart", vp.id),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(converges(), before);
    }));
}

/// A Route published before Orbit recorded what dev-server upstream Caddy serves has it unknown. The first stop or start
/// of the dev server converges the node either way and records it; a later change that leaves it as published does not.
#[test]
fn an_unknown_published_dev_server_counts_as_stale() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|kind, _| {
        Ok(match kind {
            action::PROCESS_CREATE | action::PROCESS_START => json!({"state": "active"}),
            action::PROCESS_STOP => json!({"state": "inactive"}),
            _ => json!({}),
        })
    });
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (i, _) = dev_instance_with_route(&agent).await;
        let now = Utc::now();
        idb::set_container(i, "c1", "10.253.0.30", "main", "abc1234", now)
            .await
            .unwrap();
        let vp = db::processes::insert_process(
            &db::processes::NewProcess {
                node: "prod".into(),
                instance_id: Some(i),
                project_process_id: None,
                name: "vp-dev".into(),
                runtime: "systemd".into(),
                spec:
                    json!({"command": ["vp", "dev", "--host=0.0.0.0", "--port=5173", "--strictPort",
                                         "--base=/__orbit/vite/"],
                             "preset": "vp-dev", "preset_version": 1})
                    .as_object()
                    .unwrap()
                    .clone(),
                desired_state: "running".into(),
            },
            now,
        )
        .await
        .unwrap();
        db::processes::set_state(vp.id, "active", None, Some("active"), now)
            .await
            .unwrap();
        let forget = async || {
            db::sql("UPDATE routes SET published_vite = NULL, published_vite_known = 0")
                .unwrap()
                .update()
                .await
                .unwrap();
        };
        let converges = || {
            agent
                .runs()
                .into_iter()
                .filter(|r| r.kind == action::ROUTE_CADDY_CONVERGE)
                .collect::<Vec<_>>()
        };
        let run = async |verb: &str| {
            let (status, res) = call(
                &s,
                Method::POST,
                &format!("/api/v1/processes/{}/{verb}", vp.id),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{verb}: {done}");
        };

        // Stop from unknown: Caddy may still serve the old port, so the node converges without the dev server.
        assert!(crate::api::routes::dev_server_stale(i).await.unwrap());
        run("stop").await;
        assert_eq!(converges().len(), 1, "the stop converges");
        assert_eq!(converges()[0].params["sites"][0].get("vite_upstream"), None);
        assert!(!crate::api::routes::dev_server_stale(i).await.unwrap());

        // Start from unknown converges with the dev server.
        forget().await;
        run("start").await;
        assert_eq!(converges().len(), 2, "the start converges");
        assert_eq!(
            converges()[1].params["sites"][0]["vite_upstream"],
            "http://10.253.0.30:5173"
        );

        // Recorded now: a restart that keeps the dev server converges nothing.
        run("restart").await;
        assert_eq!(converges().len(), 2);
    }));
}

/// A test Gateway whose held Process and deploy converges wait only 300 ms for another Route publication.
fn short_hold_wait(dir: &tempfile::TempDir, key: &str, agent: &Arc<Agent>) -> laravel::Application {
    crate::app::testing_on_changed(
        &dir.path().join("gateway.db"),
        key,
        Arc::clone(agent),
        Arc::new(crate::bootstrap::testing::FakeBootstrap::default()),
        |s| s.process_admission_wait = std::time::Duration::from_millis(300),
    )
}

/// A Process change whose dev-server converge finds another Route publication holding the node waits for it, then
/// reads again what Caddy serves: it converges when Caddy still serves another dev server, and skips when the
/// holder's converge already published the one the Instance runs. Until a node's first converge after an upgrade,
/// every active app Route has its published dev server unknown, so every Process change needs this converge.
#[test]
fn a_dev_server_converge_waits_for_another_publication() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|kind, _| {
        Ok(match kind {
            action::PROCESS_CREATE | action::PROCESS_START => json!({"state": "active"}),
            action::PROCESS_STOP => json!({"state": "inactive"}),
            _ => json!({}),
        })
    });
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (i, r) = dev_instance_with_route(&agent).await;
        let now = Utc::now();
        idb::set_container(i, "c1", "10.253.0.30", "main", "abc1234", now)
            .await
            .unwrap();
        let vp = db::processes::insert_process(
            &db::processes::NewProcess {
                node: "prod".into(),
                instance_id: Some(i),
                project_process_id: None,
                name: "vp-dev".into(),
                runtime: "systemd".into(),
                spec:
                    json!({"command": ["vp", "dev", "--host=0.0.0.0", "--port=5173", "--strictPort",
                                         "--base=/__orbit/vite/"],
                             "preset": "vp-dev", "preset_version": 1})
                    .as_object()
                    .unwrap()
                    .clone(),
                desired_state: "running".into(),
            },
            now,
        )
        .await
        .unwrap();
        db::processes::set_state(vp.id, "active", None, Some("active"), now)
            .await
            .unwrap();
        let converges = || {
            agent
                .runs()
                .into_iter()
                .filter(|r| r.kind == action::ROUTE_CADDY_CONVERGE)
                .count()
        };
        let begin = async |verb: &str| {
            let (status, res) = call(
                &s,
                Method::POST,
                &format!("/api/v1/processes/{}/{verb}", vp.id),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            let id = res["data"]["id"].as_str().unwrap().to_owned();
            // The Operation reaches its converge and waits for the hold.
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            id
        };
        let succeeded = async |id: &str| {
            let done = finished(&s, id).await;
            assert_eq!(done["status"], "succeeded", "{done}");
        };

        // Unknown and held: the stop waits for the hold, then converges.
        assert!(crate::api::routes::dev_server_stale(i).await.unwrap());
        let held = s.route_locks.claim(&["prod".into()]).unwrap();
        let op = begin("stop").await;
        assert_eq!(converges(), 0, "no converge while the hold is taken");
        drop(held);
        succeeded(&op).await;
        assert_eq!(converges(), 1, "the stop converges once the hold ends");

        // The holder publishes the dev server the start brings back: the start waits, then skips its converge.
        let held = s.route_locks.claim(&["prod".into()]).unwrap();
        let op = begin("start").await;
        rdb::set_published_vite(r, Some("http://10.253.0.30:5173"))
            .await
            .unwrap();
        drop(held);
        succeeded(&op).await;
        assert_eq!(
            converges(),
            1,
            "the holder already published the dev server"
        );
        assert!(!crate::api::routes::dev_server_stale(i).await.unwrap());
    }));
}

/// A failed APP_URL write puts the Route, the Instance's domain and its APP_URL back, and serves the old name again.
#[test]
fn a_failed_app_url_write_puts_the_route_back() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(failing_env_write);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (i, r) = dev_instance_with_route(&agent).await;
        let uri = format!("/api/v1/routes/{r}");
        let (status, res) = call(
            &s,
            Method::PATCH,
            &uri,
            Some(json!({"domain": "store.orbit"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(done.to_string().contains("route.app_url_failed"), "{done}");

        assert_eq!(rdb::get(r).await.unwrap().unwrap().domain, "shop.orbit");
        let instance = idb::get(i).await.unwrap().unwrap();
        assert_eq!(app_url(&instance), "https://shop.orbit");
        assert_eq!(instance.domain.as_deref(), Some("shop.orbit"));
        let kinds: Vec<_> = agent.runs().iter().map(|r| r.kind.clone()).collect();
        assert_eq!(
            kinds,
            [
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT,
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT
            ]
        );
        // The rollback writes the previous APP_URL back; here the node refuses that write too.
        assert_eq!(
            agent.runs()[3].params["set"],
            json!([{"key": "APP_URL", "value": "https://shop.orbit"}])
        );
        assert!(
            done.to_string()
                .contains("writing the previous APP_URL back failed too"),
            "{done}"
        );
    }));
}

/// A failed route:update restores the APP_URL the Instance stored before, not `https://<old domain>`: a customized
/// value comes back verbatim, and an Instance that stored none loses the line the forward write added.
#[test]
fn a_failed_update_restores_the_previous_app_url() {
    for before in [Some("https://shop.orbit/app"), None] {
        let dir = tempfile::tempdir().unwrap();
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let agent = Agent::new(failing_env_write);
        let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let s = state(&app).await;
            let (i, r) = dev_instance_with_route(&agent).await;
            match before {
                Some(url) => idb::put_environment(i, "APP_URL", &json!(url))
                    .await
                    .unwrap(),
                None => idb::delete_environment(i, "APP_URL").await.unwrap(),
            }
            let (status, res) = call(
                &s,
                Method::PATCH,
                &format!("/api/v1/routes/{r}"),
                Some(json!({"domain": "store.orbit"})),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "failed", "{done}");

            let instance = idb::get(i).await.unwrap().unwrap();
            assert_eq!(instance.domain.as_deref(), Some("shop.orbit"));
            assert_eq!(
                instance.environment.get("APP_URL").and_then(Value::as_str),
                before
            );
            let rollback = &agent.runs()[3];
            assert_eq!(rollback.kind, action::INSTANCE_SYNC_ENVIRONMENT);
            match before {
                Some(url) => assert_eq!(
                    rollback.params["set"],
                    json!([{"key": "APP_URL", "value": url}])
                ),
                None => assert_eq!(rollback.params["remove"][0]["key"], "APP_URL"),
            }
        }));
    }
}

/// When the `.env` write succeeds but a unit fails to render for the new domain, the rollback writes the restored
/// APP_URL to the `.env` again, so it never names a domain without a Route; a rollback that runs again after a
/// Gateway restart does the same.
#[test]
fn a_route_rollback_writes_the_restored_app_url_back() {
    // A unit fails to start once it is rendered for the new domain.
    fn failing_render(kind: &str, params: &Value) -> Result<Value, String> {
        match kind {
            action::PROCESS_CREATE
                if params["environment"]["ORBIT_DEV_SERVER_HOST"] == "new.shop.orbit" =>
            {
                Err("process.start_failed: vp dev exited".into())
            }
            _ => Ok(json!({})),
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(failing_render);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let i = dev_instance_without_route(&agent).await;
        idb::put_environment(i, "APP_URL", &json!("https://old.orbit"))
            .await
            .unwrap();
        let vp = db::processes::insert_process(
            &db::processes::NewProcess {
                node: "prod".into(),
                instance_id: Some(i),
                project_process_id: None,
                name: "vp-dev".into(),
                runtime: "systemd".into(),
                spec:
                    json!({"command": ["vp", "dev", "--host=0.0.0.0", "--port=5173", "--strictPort",
                                         "--base=/__orbit/vite/"],
                             "preset": "vp-dev", "preset_version": 1})
                    .as_object()
                    .unwrap()
                    .clone(),
                desired_state: "running".into(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        db::processes::set_state(vp.id, "active", None, Some("active"), Utc::now())
            .await
            .unwrap();
        let env_writes = || {
            agent
                .runs()
                .into_iter()
                .filter(|r| r.kind == action::INSTANCE_SYNC_ENVIRONMENT)
                .map(|r| r.params["set"][0]["value"].clone())
                .collect::<Vec<_>>()
        };

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "new.shop.orbit", "instance_id": i})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(done.to_string().contains("route.app_url_failed"), "{done}");
        assert!(
            !done.to_string().contains("failed too"),
            "the write back succeeded: {done}"
        );
        let inst = idb::get(i).await.unwrap().unwrap();
        assert_eq!(app_url(&inst), "https://old.orbit");
        assert_eq!(
            env_writes(),
            [json!("https://new.shop.orbit"), json!("https://old.orbit")]
        );

        // A Gateway restart after the rollback put the records and Caddy back, before the write back: the resumed
        // rollback writes it with its own order id.
        let route = rdb::by_domain("new.shop.orbit").await.unwrap().unwrap();
        let op = crate::operations::record(
            "prod",
            "route.create",
            json!({"route_id": route.id, "node": "prod"}),
        )
        .await
        .unwrap();
        for (step, result) in [
            ("forward.converge", json!({})),
            (
                "forward.record",
                json!({"snapshot": {"domain": null, "app_url": "https://old.orbit"}}),
            ),
            (
                "rollback.start",
                json!({"error": "route.app_url_failed: render failed"}),
            ),
            ("rollback.record", json!({})),
            ("rollback.converge", json!({})),
        ] {
            db::put_operation_step(op.id, step, &result, Utc::now())
                .await
                .unwrap();
        }
        crate::operations::resume(&s).await.unwrap();
        let resumed = finished(&s, &op.id.to_string()).await;
        assert_eq!(resumed["status"], "failed", "{resumed}");
        assert_eq!(
            env_writes(),
            [
                json!("https://new.shop.orbit"),
                json!("https://old.orbit"),
                json!("https://old.orbit")
            ]
        );
        let op_prefix = op.id.to_string();
        assert!(
            agent
                .wire_orders()
                .iter()
                .any(|w| w.order.id.starts_with(&op_prefix)
                    && w.order.id.ends_with(".rollback-app-url")),
            "the resumed rollback sends its named write"
        );
    }));
}

/// A dev Instance created without a domain stores no `APP_URL`. When its route:create fails after the `.env` write, the
/// rollback removes the line the forward write put there, so `.env` keeps no withdrawn domain.
#[test]
fn a_route_rollback_without_a_previous_app_url_removes_the_line() {
    fn failing_render(kind: &str, params: &Value) -> Result<Value, String> {
        match kind {
            action::PROCESS_CREATE
                if params["environment"]["ORBIT_DEV_SERVER_HOST"] == "new.shop.orbit" =>
            {
                Err("process.start_failed: vp dev exited".into())
            }
            _ => Ok(json!({})),
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(failing_render);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let i = dev_instance_without_route(&agent).await;
        let vp = db::processes::insert_process(
            &db::processes::NewProcess {
                node: "prod".into(),
                instance_id: Some(i),
                project_process_id: None,
                name: "vp-dev".into(),
                runtime: "systemd".into(),
                spec:
                    json!({"command": ["vp", "dev", "--host=0.0.0.0", "--port=5173", "--strictPort",
                                         "--base=/__orbit/vite/"],
                             "preset": "vp-dev", "preset_version": 1})
                    .as_object()
                    .unwrap()
                    .clone(),
                desired_state: "running".into(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        db::processes::set_state(vp.id, "active", None, Some("active"), Utc::now())
            .await
            .unwrap();

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "new.shop.orbit", "instance_id": i})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(done.to_string().contains("route.app_url_failed"), "{done}");
        assert!(!done.to_string().contains("failed too"), "{done}");
        let inst = idb::get(i).await.unwrap().unwrap();
        assert_eq!(inst.environment.get("APP_URL"), None);

        let writes: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::INSTANCE_SYNC_ENVIRONMENT)
            .map(|r| r.params)
            .collect();
        assert_eq!(writes.len(), 2, "{writes:?}");
        assert_eq!(
            writes[0]["set"],
            json!([{"key": "APP_URL", "value": "https://new.shop.orbit"}])
        );
        assert_eq!(writes[1]["set"], json!([]));
        assert_eq!(
            writes[1]["remove"],
            json!([{
                "key": "APP_URL",
                "fingerprint": crate::operations::attach::fingerprint("APP_URL", "https://new.shop.orbit"),
            }])
        );
    }));
}

/// A first write of `APP_URL` needs no `remove`, so an agent from before it takes the write; the rollback's removal
/// needs it, so that agent gets none and the rollback says why.
#[test]
fn an_app_url_write_reaches_an_old_agent_and_its_removal_waits_for_the_update() {
    fn failing_render(kind: &str, params: &Value) -> Result<Value, String> {
        match kind {
            action::PROCESS_CREATE
                if params["environment"]["ORBIT_DEV_SERVER_HOST"] == "new.shop.orbit" =>
            {
                Err("process.start_failed: vp dev exited".into())
            }
            _ => Ok(json!({})),
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(failing_render);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let i = dev_instance_without_route(&agent).await;
        let vp = db::processes::insert_process(
            &db::processes::NewProcess {
                node: "prod".into(),
                instance_id: Some(i),
                project_process_id: None,
                name: "vp-dev".into(),
                runtime: "systemd".into(),
                spec: json!({"command": ["vp", "dev"], "preset": "vp-dev", "preset_version": 1})
                    .as_object()
                    .unwrap()
                    .clone(),
                desired_state: "running".into(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        db::processes::set_state(vp.id, "active", None, Some("active"), Utc::now())
            .await
            .unwrap();
        agent.as_old_agent();

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "new.shop.orbit", "instance_id": i})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(done.to_string().contains("node.agent_outdated"), "{done}");
        let writes: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::INSTANCE_SYNC_ENVIRONMENT)
            .map(|r| r.params)
            .collect();
        assert_eq!(writes.len(), 1, "{writes:?}");
        assert_eq!(
            crate::bus::fake::old_agent::refusal(action::INSTANCE_SYNC_ENVIRONMENT, &writes[0]),
            None
        );
    }));
}

/// A production Instance that stores no `APP_URL`: the rollback renders its live release's `.env` whole from the
/// restored store, so the withdrawn domain's line goes with it.
#[test]
fn a_production_route_rollback_without_a_previous_app_url_renders_no_line() {
    fn failing_release_env(kind: &str, params: &Value) -> Result<Value, String> {
        match kind {
            action::INSTANCE_RELEASE_ENVIRONMENT
                if params["environment"]
                    .as_str()
                    .is_some_and(|e| e.contains("APP_URL=https://shop.example.com")) =>
            {
                Err("instance.release_environment_failed: disk full".into())
            }
            _ => Ok(json!({})),
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(failing_release_env);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let now = Utc::now();
        db::insert_node("prod", "10.0.0.7", &[], now).await.unwrap();
        db::set_role("prod", "app-prod", "active", now)
            .await
            .unwrap();
        db::record_seal_key("prod", &agent.seal_key("prod"))
            .await
            .unwrap();
        db::record_heartbeat("prod", "0.1.0", now).await.unwrap();
        let i = crate::api::instances::tests::instance_on("prod", "shop", "laravel-app", "active")
            .await;
        idb::set_production(i, i, "main", "abc1234", now)
            .await
            .unwrap();
        idb::set_release(
            i,
            &idb::Release {
                container: Some("orbit-shop"),
                address: Some("10.253.0.40"),
                live: Some("20261208000000"),
                old: None,
                artifact: None,
            },
            now,
        )
        .await
        .unwrap();
        idb::put_environment(i, "APP_KEY", &json!("base64:k"))
            .await
            .unwrap();

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "shop.example.com", "publication": "public", "instance_id": i})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(done.to_string().contains("route.app_url_failed"), "{done}");
        assert!(!done.to_string().contains("failed too"), "{done}");

        let renders: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::INSTANCE_RELEASE_ENVIRONMENT)
            .map(|r| r.params["environment"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(renders.len(), 2, "{renders:?}");
        assert!(!renders[1].contains("APP_URL"), "{}", renders[1]);
        assert!(renders[1].contains("APP_KEY=base64:k"));
    }));
}

/// N parallel route:create calls on one node admit exactly one at a time, refuse the rest with
/// 409 `route.publication_held`, and once all finish every active Route is in the final published
/// Caddy site set.
#[test]
fn parallel_route_creates_admit_one_at_a_time_and_publish_every_active_route() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let now = Utc::now();
        db::insert_node("prod", "10.0.0.7", &[], now).await.unwrap();
        db::set_role("prod", "app-dev", "active", now)
            .await
            .unwrap();
        db::record_seal_key("prod", &agent.seal_key("prod"))
            .await
            .unwrap();
        db::record_heartbeat("prod", "0.1.0", now).await.unwrap();

        let total = 8usize;
        let mut remaining: Vec<String> = (0..total).map(|i| format!("r{i}.orbit")).collect();
        let mut rounds = 0usize;

        while !remaining.is_empty() {
            rounds += 1;
            agent.hold(true);
            let wave = remaining.clone();
            let responses = join_all(wave.iter().map(|domain| {
                let s = s.clone();
                let domain = domain.clone();
                async move {
                    let res = call(
                        &s,
                        Method::POST,
                        "/api/v1/routes",
                        Some(json!({
                            "domain": domain,
                            "node": "prod",
                            "upstream": "http://10.0.0.9:8080",
                        })),
                    )
                    .await;
                    (domain, res)
                }
            }))
            .await;

            let mut admitted = Vec::new();
            let mut next_remaining = Vec::new();
            for (domain, (status, body)) in responses {
                match status {
                    StatusCode::ACCEPTED => {
                        admitted.push((domain, body["data"]["id"].as_str().unwrap().to_owned()));
                    }
                    StatusCode::CONFLICT => {
                        assert_eq!(
                            body["error"]["code"], "route.publication_held",
                            "expected route.publication_held for {domain}, got {body}"
                        );
                        next_remaining.push(domain);
                    }
                    other => panic!("unexpected status {other} for {domain}: {body}"),
                }
            }
            assert_eq!(
                admitted.len(),
                1,
                "round {rounds}: expected exactly 1 admitted route.create out of {}, got {}: {:?}",
                wave.len(),
                admitted.len(),
                admitted
            );

            // Wait until the admitted Operation dispatches its converge order, then release it.
            for _ in 0..100 {
                if agent.pending_count() >= 1 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(
                agent.pending_count(),
                1,
                "expected 1 in-flight converge order on round {rounds}"
            );
            s.bus.release_held();

            let done = finished(&s, &admitted[0].1).await;
            assert_eq!(done["status"], "succeeded", "{done}");
            remaining = next_remaining;
        }

        assert_eq!(rounds, total);
        let stored = rdb::list(Some("prod"), None, None, 100).await.unwrap();
        assert_eq!(stored.len(), total);
        assert!(stored.iter().all(|r| r.status == "active"), "{stored:?}");

        let runs = agent.runs();
        let converges: Vec<_> = runs
            .iter()
            .filter(|r| r.kind == action::ROUTE_CADDY_CONVERGE)
            .collect();
        assert_eq!(converges.len(), total);
        let final_domains: BTreeSet<String> = converges.last().unwrap().params["sites"]
            .as_array()
            .unwrap()
            .iter()
            .map(|site| site["domain"].as_str().unwrap().to_owned())
            .collect();
        let expected_domains: BTreeSet<String> = stored.into_iter().map(|r| r.domain).collect();
        assert_eq!(final_domains, expected_domains);
    }));
}

async fn online_node(agent: &Agent, name: &str, host: &str, roles: &[&str]) {
    let now = Utc::now();
    db::insert_node(name, host, &[], now).await.unwrap();
    for role in roles {
        db::set_role(name, role, "active", now).await.unwrap();
    }
    db::record_seal_key(name, &agent.seal_key(name))
        .await
        .unwrap();
    db::record_heartbeat(name, "0.1.0", now).await.unwrap();
}

async fn wait_pending(agent: &Agent, expected: usize) {
    for _ in 0..200 {
        if agent.pending_count() >= expected {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!(
        "timed out waiting for {expected} pending orders (got {})",
        agent.pending_count()
    );
}

/// While a Route publication holds a node, every Route-changing endpoint and every Instance
/// endpoint that converges Caddy on that node answers 409 `route.publication_held` without
/// mutating state, while another node and Caddy-free Instance operations proceed.
#[test]
fn route_publication_hold_blocks_every_route_and_caddy_instance_endpoint_on_same_node() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        online_node(&agent, "prod", "10.0.0.7", &["app-dev", "app-prod"]).await;
        online_node(&agent, "other", "10.0.0.8", &["app-dev"]).await;

        let proxy_route = route("existing.orbit", None, "active").await;
        let inst_with_route =
            crate::api::instances::tests::instance_on("prod", "shop", "laravel-app", "active")
                .await;
        idb::rename(inst_with_route, None, Some("shop.orbit"), Utc::now())
            .await
            .unwrap();
        let app_route = route("shop.orbit", Some(inst_with_route), "active").await;
        let inst_without_route =
            crate::api::instances::tests::instance_on("prod", "worker", "laravel-app", "active")
                .await;
        let inst_other =
            crate::api::instances::tests::instance_on("other", "remote", "laravel-app", "active")
                .await;
        // Project with no Instance yet for testing instance:create with and without domain.
        let (st, res) = call(
            &s,
            Method::POST,
            "/api/v1/projects",
            Some(json!({
                "slug": "fresh",
                "type": "laravel-app",
                "repository_url": "https://github.com/acme/fresh.git",
                "root": "public",
                "default_branch": "main",
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "{res}");

        // Hold a route.create on `prod`.
        agent.hold(true);
        let (st, held_op) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({
                "domain": "holder.orbit",
                "node": "prod",
                "upstream": "http://10.0.0.9:8080",
            })),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{held_op}");
        wait_pending(&agent, 1).await;

        let assert_held = |label: &str, (status, body): (StatusCode, Value)| {
            assert_eq!(status, StatusCode::CONFLICT, "{label}: {body}");
            assert_eq!(
                body["error"]["code"], "route.publication_held",
                "{label}: {body}"
            );
        };

        // All 5 Route endpoints + instance:rename (domain).
        assert_held(
            "route.create",
            call(
                &s,
                Method::POST,
                "/api/v1/routes",
                Some(json!({
                    "domain": "blocked.orbit",
                    "node": "prod",
                    "upstream": "http://10.0.0.9:8080",
                })),
            )
            .await,
        );
        assert_held(
            "route.caddy_converge",
            call(
                &s,
                Method::POST,
                "/api/v1/routes/converge",
                Some(json!({"node": "prod"})),
            )
            .await,
        );
        assert_held(
            "route.update",
            call(
                &s,
                Method::PATCH,
                &format!("/api/v1/routes/{proxy_route}"),
                Some(json!({"domain": "renamed.orbit"})),
            )
            .await,
        );
        assert_held(
            "route.destroy",
            call(
                &s,
                Method::DELETE,
                &format!("/api/v1/routes/{proxy_route}"),
                None,
            )
            .await,
        );
        assert_held(
            "route.target_set",
            call(
                &s,
                Method::PUT,
                &format!("/api/v1/routes/{app_route}/target"),
                Some(json!({"instance_id": inst_with_route})),
            )
            .await,
        );
        assert_held(
            "instance.rename",
            call(
                &s,
                Method::POST,
                &format!("/api/v1/instances/{inst_with_route}/rename"),
                Some(json!({"domain": "shop2.orbit"})),
            )
            .await,
        );

        // Instance create (with domain), clone, destroy (with active route), transfer (source & dest).
        assert_held(
            "instance.create with domain",
            call(
                &s,
                Method::POST,
                "/api/v1/instances",
                Some(json!({
                    "project": "fresh",
                    "node": "prod",
                    "name": "default",
                    "domain": "fresh.orbit",
                })),
            )
            .await,
        );
        assert!(
            !rdb::domain_taken("fresh.orbit", None).await.unwrap(),
            "refused instance.create must roll back its Route"
        );
        assert_held(
            "instance.clone",
            call(
                &s,
                Method::POST,
                &format!("/api/v1/instances/{inst_other}/clone"),
                Some(json!({
                    "node": "prod",
                    "name": "production",
                    "domain": "remote-prod.orbit",
                })),
            )
            .await,
        );
        assert!(!rdb::domain_taken("remote-prod.orbit", None).await.unwrap());
        assert_held(
            "instance.destroy with active route",
            call(
                &s,
                Method::DELETE,
                &format!("/api/v1/instances/{inst_with_route}"),
                None,
            )
            .await,
        );
        assert_eq!(
            idb::get(inst_with_route).await.unwrap().unwrap().status,
            idb::status::ACTIVE,
            "refused instance.destroy must leave Instance active"
        );
        assert_held(
            "instance.transfer source",
            call(
                &s,
                Method::POST,
                &format!("/api/v1/instances/{inst_with_route}/transfer"),
                Some(json!({"node": "other"})),
            )
            .await,
        );
        assert_held(
            "instance.transfer destination",
            call(
                &s,
                Method::POST,
                &format!("/api/v1/instances/{inst_other}/transfer"),
                Some(json!({"node": "prod"})),
            )
            .await,
        );

        // A different node is not held by `prod`.
        let (st, other_op) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({
                "domain": "other-node.orbit",
                "node": "other",
                "upstream": "http://10.0.0.9:8080",
            })),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{other_op}");

        // Caddy-free Instance operations on `prod` are not blocked.
        let (st, no_domain_create) = call(
            &s,
            Method::POST,
            "/api/v1/instances",
            Some(json!({
                "project": "fresh",
                "node": "prod",
                "name": "default",
            })),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{no_domain_create}");
        let (st, no_route_destroy) = call(
            &s,
            Method::DELETE,
            &format!("/api/v1/instances/{inst_without_route}"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{no_route_destroy}");

        // Release and finish everything cleanly.
        s.bus.release_held();
        for op in [held_op, other_op, no_domain_create, no_route_destroy] {
            let done = finished(&s, op["data"]["id"].as_str().unwrap()).await;
            assert_ne!(done["status"], "running", "{done}");
        }
    }));
}

fn instance_agent_answer(kind: &str, _: &Value) -> Result<Value, String> {
    match kind {
        action::INSTANCE_CREATE => Ok(json!({
            "container": "instance-10",
            "address": "10.253.0.10",
            "branch": "main",
            "commit": "abc1234",
            "conn": {"environment_id": "env-1"},
            "volume": "vol-1",
        })),
        action::INSTANCE_SOURCE_READ => Ok(json!({
            "dirty": false,
            "branch": "main",
            "commit": "abc1234",
        })),
        action::INSTANCE_TRANSFER_EXPORT => Ok(json!({
            "sha256": "deadbeef",
            "bytes": 1024,
        })),
        action::INSTANCE_TRANSFER_IMPORT => Ok(json!({
            "container": "instance-20",
            "address": "10.253.1.20",
        })),
        _ => Ok(json!({})),
    }
}

/// Instance create (with domain), clone, destroy (with active Route) and transfer each hold
/// Route publication on their node(s) across the entire job and release it when done.
#[test]
fn instance_operations_that_converge_caddy_hold_route_publication_until_finished() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(instance_agent_answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        online_node(&agent, "dev", "10.0.0.5", &["app-dev"]).await;
        online_node(&agent, "dev2", "10.0.0.6", &["app-dev"]).await;
        online_node(&agent, "prod", "10.0.0.7", &["app-prod"]).await;

        let (st, res) = call(
            &s,
            Method::POST,
            "/api/v1/projects",
            Some(json!({
                "slug": "shop",
                "type": "laravel-app",
                "repository_url": "https://github.com/acme/shop.git",
                "root": "public",
                "default_branch": "main",
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "{res}");

        let check_held = |node: &str| {
            let s = s.clone();
            let node = node.to_owned();
            async move {
                let (st, res) = call(
                    &s,
                    Method::POST,
                    "/api/v1/routes/converge",
                    Some(json!({"node": node})),
                )
                .await;
                assert_eq!(st, StatusCode::CONFLICT, "{res}");
                assert_eq!(res["error"]["code"], "route.publication_held", "{res}");
            }
        };

        // 1. instance.create with domain holds `dev`.
        agent.hold(true);
        let (st, op) = call(
            &s,
            Method::POST,
            "/api/v1/instances",
            Some(json!({
                "project": "shop",
                "node": "dev",
                "name": "default",
                "domain": "shop.orbit",
            })),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{op}");
        let dev_id = op["data"]["input"]["instance_id"].as_i64().unwrap();
        wait_pending(&agent, 1).await;
        check_held("dev").await;
        s.bus.release_held();
        let done = finished(&s, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        // 2. instance.clone holds `prod`.
        agent.hold(true);
        let (st, op) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{dev_id}/clone"),
            Some(json!({
                "node": "prod",
                "name": "production",
                "domain": "shop-prod.orbit",
            })),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{op}");
        let prod_id = op["data"]["input"]["instance_id"].as_i64().unwrap();
        wait_pending(&agent, 1).await;
        check_held("prod").await;
        s.bus.release_held();
        let done = finished(&s, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        // 3. instance.transfer holds both source (`dev`) and destination (`dev2`).
        agent.hold(true);
        let (st, op) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{dev_id}/transfer"),
            Some(json!({"node": "dev2"})),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{op}");
        wait_pending(&agent, 1).await;
        check_held("dev").await;
        check_held("dev2").await;
        s.bus.release_held();
        let done = finished(&s, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        // 4. instance.destroy (with active Route on `prod`) holds `prod`.
        agent.hold(true);
        let (st, op) = call(
            &s,
            Method::DELETE,
            &format!("/api/v1/instances/{prod_id}"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{op}");
        wait_pending(&agent, 1).await;
        check_held("prod").await;
        s.bus.release_held();
        let done = finished(&s, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        // Once released, `prod` admits route:converge again.
        let (st, op) = call(
            &s,
            Method::POST,
            "/api/v1/routes/converge",
            Some(json!({"node": "prod"})),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{op}");
        let done = finished(&s, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
    }));
}

/// A deploy holds no Route publication for its run: while the agent still deploys, an Instance
/// create with a Route and a Route converge on the same node are admitted.
#[test]
fn a_long_deploy_does_not_hold_route_publication_on_its_node() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    // Each created container gets its own name and address.
    let agent = Agent::new(|kind, params| {
        if kind == action::INSTANCE_CREATE {
            let id = params["instance_id"].as_i64().unwrap_or(0);
            return Ok(json!({
                "container": format!("instance-{id}"),
                "address": format!("10.253.0.{}", 10 + id),
                "branch": "main",
                "commit": "abc1234",
                "conn": {"environment_id": format!("env-{id}")},
                "volume": format!("vol-{id}"),
            }));
        }
        instance_agent_answer(kind, params)
    });
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        online_node(&agent, "dev", "10.0.0.5", &["app-dev"]).await;
        let (st, res) = call(
            &s,
            Method::POST,
            "/api/v1/projects",
            Some(json!({
                "slug": "shop",
                "type": "laravel-app",
                "repository_url": "https://github.com/acme/shop.git",
                "root": "public",
                "default_branch": "main",
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "{res}");
        let (st, op) = call(
            &s,
            Method::POST,
            "/api/v1/instances",
            Some(json!({"project": "shop", "node": "dev", "name": "default", "domain": "shop.orbit"})),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{op}");
        let dev_id = op["data"]["input"]["instance_id"].as_i64().unwrap();
        let done = finished(&s, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        let (st, res) = call(
            &s,
            Method::POST,
            "/api/v1/projects",
            Some(json!({
                "slug": "blog",
                "type": "laravel-app",
                "repository_url": "https://github.com/acme/blog.git",
                "root": "public",
                "default_branch": "main",
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "{res}");
        agent.hold_kind(action::INSTANCE_DEPLOY);
        let (st, deploy) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{dev_id}/deploy"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{deploy}");
        wait_pending(&agent, 1).await;

        let (st, create) = call(
            &s,
            Method::POST,
            "/api/v1/instances",
            Some(json!({"project": "blog", "node": "dev", "name": "default", "domain": "blog.orbit"})),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{create}");
        let done = finished(&s, create["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let (st, converge) = call(
            &s,
            Method::POST,
            "/api/v1/routes/converge",
            Some(json!({"node": "dev"})),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{converge}");
        let done = finished(&s, converge["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(agent.pending_count(), 1, "the deploy is still running");
        s.bus.release_held();
        let done = finished(&s, deploy["data"]["id"].as_str().unwrap()).await;
        assert_ne!(done["status"], "running", "{done}");
    }));
}

/// On Gateway restart, `operations::resume` reclaims the per-node Route publication hold for
/// running Route operations and Route-publishing Instance operations so concurrent requests
/// answer 409 `route.publication_held` until the resumed job completes.
#[test]
fn resume_reclaims_route_publication_hold_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(instance_agent_answer);

    // Gateway #1 starts a route.create on `prod` and an instance.create (with domain) on `dev`
    // and stops while both are still running.
    let (route_op_id, inst_op_id) = {
        let app = crate::app::testing_on(&db_path, &key, Arc::clone(&agent));
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let s = state(&app).await;
            online_node(&agent, "prod", "10.0.0.7", &["app-dev"]).await;
            online_node(&agent, "dev", "10.0.0.5", &["app-dev"]).await;
            let (st, res) = call(
                &s,
                Method::POST,
                "/api/v1/projects",
                Some(json!({
                    "slug": "shop",
                    "type": "laravel-app",
                    "repository_url": "https://github.com/acme/shop.git",
                    "root": "public",
                    "default_branch": "main",
                })),
            )
            .await;
            assert_eq!(st, StatusCode::CREATED, "{res}");

            agent.hold(true);
            let (st, r_op) = call(
                &s,
                Method::POST,
                "/api/v1/routes",
                Some(json!({
                    "domain": "docs.orbit",
                    "node": "prod",
                    "upstream": "http://10.0.0.9:8080",
                })),
            )
            .await;
            assert_eq!(st, StatusCode::ACCEPTED, "{r_op}");
            let (st, i_op) = call(
                &s,
                Method::POST,
                "/api/v1/instances",
                Some(json!({
                    "project": "shop",
                    "node": "dev",
                    "name": "default",
                    "domain": "shop.orbit",
                })),
            )
            .await;
            assert_eq!(st, StatusCode::ACCEPTED, "{i_op}");
            wait_pending(&agent, 2).await;
            (
                r_op["data"]["id"].as_str().unwrap().to_owned(),
                i_op["data"]["id"].as_str().unwrap().to_owned(),
            )
        }))
    };

    // Gateway #2 boots on the same SQLite DB with receipts still held, resumes both ops,
    // and must refuse new Route publications on both `prod` and `dev` until they finish.
    let app2 = crate::app::testing_on(&db_path, &key, Arc::clone(&agent));
    laravel::testing::__run(app2.scope(async || {
        let s = state(&app2).await;
        crate::operations::resume(&s).await.unwrap();

        for node in ["prod", "dev"] {
            let (st, res) = call(
                &s,
                Method::POST,
                "/api/v1/routes",
                Some(json!({
                    "domain": format!("after-{node}.orbit"),
                    "node": node,
                    "upstream": "http://10.0.0.9:8080",
                })),
            )
            .await;
            assert_eq!(st, StatusCode::CONFLICT, "{node}: {res}");
            assert_eq!(
                res["error"]["code"], "route.publication_held",
                "{node}: {res}"
            );
        }

        // Wait for the resumed jobs to re-send their orders, then release receipts.
        wait_pending(&agent, 4).await;
        s.bus.release_held();

        let done_r = finished(&s, &route_op_id).await;
        assert_eq!(done_r["status"], "succeeded", "{done_r}");
        let done_i = finished(&s, &inst_op_id).await;
        assert_eq!(done_i["status"], "succeeded", "{done_i}");

        // Both nodes are free again.
        for node in ["prod", "dev"] {
            let (st, res) = call(
                &s,
                Method::POST,
                "/api/v1/routes",
                Some(json!({
                    "domain": format!("after-{node}.orbit"),
                    "node": node,
                    "upstream": "http://10.0.0.9:8080",
                })),
            )
            .await;
            assert_eq!(st, StatusCode::ACCEPTED, "{node}: {res}");
            let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{done}");
        }
    }));
}

async fn second_dev_instance(project_id: i64, name: &str, address: &str) -> i64 {
    let now = Utc::now();
    let second = idb::insert(
        &idb::NewInstance {
            project_id,
            node: "prod".into(),
            name: name.into(),
            branch: Some(name.into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: serde_json::Map::new(),
        },
        now,
    )
    .await
    .unwrap();
    idb::set_container(second.id, "instance-2", address, name, "abc1234", now)
        .await
        .unwrap();
    idb::set_status(second.id, idb::status::ACTIVE, now)
        .await
        .unwrap();
    idb::set_power(second.id, idb::power::AWAKE, now)
        .await
        .unwrap();
    second.id
}

/// A Route change and an Operation on an Instance it touches hold each other: route:create, route:update, target:set
/// (on the new and on the previous Instance) and route:destroy refuse while a deploy or another Instance Operation
/// runs, and a deploy refuses while a Route change of its Instance runs.
#[test]
fn route_changes_and_instance_operations_hold_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (first, r) = dev_instance_with_route(&agent).await;
        let project_id = idb::get(first).await.unwrap().unwrap().project_id;
        let second = second_dev_instance(project_id, "replacement", "10.253.0.21").await;
        let hold = async |kind: &str, instance: i64| {
            crate::operations::record("prod", kind, json!({"instance_id": instance}))
                .await
                .unwrap()
        };
        let release = async |op: db::Operation| {
            let mut done = op;
            done.status = db::Status::Succeeded;
            done.finished_at = Some(Utc::now());
            db::finish_operation(&done).await.unwrap();
        };
        let refused = |status: StatusCode, res: &Value, what: &str| {
            assert_eq!(status, StatusCode::CONFLICT, "{what}: {res}");
            assert_eq!(res["error"]["code"], "operation.target_busy", "{what}");
        };

        // A deploy of the Instance runs: its Route keeps its domain.
        let deploy = hold("instance.deploy", first).await;
        let (status, res) = call(
            &s,
            Method::PATCH,
            &format!("/api/v1/routes/{r}"),
            Some(json!({"domain": "store.orbit"})),
        )
        .await;
        refused(status, &res, "route:update");
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{first}/rename"),
            Some(json!({"domain": "store.orbit"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        release(deploy).await;
        assert_eq!(rdb::get(r).await.unwrap().unwrap().domain, "shop.orbit");

        // route:create refuses a busy target Instance.
        let busy = hold("env.sync", second).await;
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "other.orbit", "instance_id": second})),
        )
        .await;
        refused(status, &res, "route:create");
        assert!(rdb::by_domain("other.orbit").await.unwrap().is_none());

        // target:set refuses a busy new target and a busy previous Instance.
        idb::set_status(first, idb::status::FAILED, Utc::now())
            .await
            .unwrap();
        let target = format!("/api/v1/routes/{r}/target");
        let (status, res) = call(
            &s,
            Method::PUT,
            &target,
            Some(json!({"instance_id": second})),
        )
        .await;
        refused(status, &res, "target:set, new target busy");
        release(busy).await;
        let busy = hold("instance.sleep", first).await;
        let (status, res) = call(
            &s,
            Method::PUT,
            &target,
            Some(json!({"instance_id": second})),
        )
        .await;
        refused(status, &res, "target:set, previous Instance busy");

        // route:destroy refuses while its Instance is busy.
        let (status, res) = call(&s, Method::DELETE, &format!("/api/v1/routes/{r}"), None).await;
        refused(status, &res, "route:destroy");
        release(busy).await;
        assert_eq!(rdb::get(r).await.unwrap().unwrap().instance_id, Some(first));
        assert!(agent.runs().is_empty(), "nothing reached the node");

        // A Route change holds the Instance it serves: its Operation names the Instance, and a deploy refuses.
        idb::set_status(first, idb::status::ACTIVE, Utc::now())
            .await
            .unwrap();
        let (status, res) = call(
            &s,
            Method::PATCH,
            &format!("/api/v1/routes/{r}"),
            Some(json!({"publication": "public"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["input"]["instance_id"], first);
        finished(&s, res["data"]["id"].as_str().unwrap()).await;
        for kind in [
            "route.create",
            "route.update",
            "route.target_set",
            "route.destroy",
        ] {
            assert!(
                crate::operations::instances::holding_kinds().contains(&kind),
                "{kind}"
            );
            let route_op = hold(kind, first).await;
            let (status, res) = call(
                &s,
                Method::POST,
                &format!("/api/v1/instances/{first}/deploy"),
                None,
            )
            .await;
            refused(status, &res, kind);
            release(route_op).await;
        }
    }));
}

/// A permitted target_set updates the new target's domain and APP_URL and writes `.env`.
#[test]
fn target_set_updates_new_target_domain_and_app_url() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (first, r) = dev_instance_with_route(&agent).await;
        let project_id = idb::get(first).await.unwrap().unwrap().project_id;
        idb::set_status(first, idb::status::FAILED, Utc::now())
            .await
            .unwrap();
        let second = second_dev_instance(project_id, "replacement", "10.253.0.21").await;

        let (status, res) = call(
            &s,
            Method::PUT,
            &format!("/api/v1/routes/{r}/target"),
            Some(json!({"instance_id": second})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["changed"], true, "{done}");
        assert_eq!(done["result"]["app_url_written"], true, "{done}");

        assert_eq!(
            rdb::get(r).await.unwrap().unwrap().instance_id,
            Some(second)
        );
        let inst = idb::get(second).await.unwrap().unwrap();
        assert_eq!(inst.domain.as_deref(), Some("shop.orbit"));
        assert_eq!(app_url(&inst), "https://shop.orbit");

        let kinds: Vec<_> = agent.runs().iter().map(|run| run.kind.clone()).collect();
        assert_eq!(
            kinds,
            [
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT
            ]
        );
        assert_eq!(
            agent.runs()[1].params["set"],
            json!([{"key": "APP_URL", "value": "https://shop.orbit"}])
        );
    }));
}

/// If writing APP_URL fails during target_set, the Route target, the new Instance's domain/APP_URL,
/// and Caddy are all restored.
#[test]
fn target_set_rolls_back_when_app_url_write_fails() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(failing_env_write);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (first, r) = dev_instance_with_route(&agent).await;
        let project_id = idb::get(first).await.unwrap().unwrap().project_id;
        idb::set_status(first, idb::status::FAILED, Utc::now())
            .await
            .unwrap();
        let second = second_dev_instance(project_id, "replacement", "10.253.0.21").await;

        let (status, res) = call(
            &s,
            Method::PUT,
            &format!("/api/v1/routes/{r}/target"),
            Some(json!({"instance_id": second})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(done.to_string().contains("route.app_url_failed"), "{done}");

        assert_eq!(rdb::get(r).await.unwrap().unwrap().instance_id, Some(first));
        let inst = idb::get(second).await.unwrap().unwrap();
        assert_eq!(inst.domain, None);
        assert_eq!(inst.environment.get("APP_URL"), None);

        // The new target stored no APP_URL: the rollback removes the line the forward write added.
        let kinds: Vec<_> = agent.runs().iter().map(|run| run.kind.clone()).collect();
        assert_eq!(
            kinds,
            [
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT,
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT,
            ]
        );
        assert_eq!(agent.runs()[3].params["remove"][0]["key"], "APP_URL");
    }));
}

async fn dev_instance_without_route(agent: &Agent) -> i64 {
    let now = Utc::now();
    db::insert_node("prod", "10.0.0.7", &[], now).await.unwrap();
    db::set_role("prod", "app-dev", "active", now)
        .await
        .unwrap();
    db::record_seal_key("prod", &agent.seal_key("prod"))
        .await
        .unwrap();
    db::record_heartbeat("prod", "0.1.0", now).await.unwrap();
    let i =
        crate::api::instances::tests::instance_on("prod", "shop", "laravel-app", "active").await;
    idb::set_power(i, idb::power::AWAKE, now).await.unwrap();
    i
}

/// Creating a Route for an Instance without a domain sets instances.domain and APP_URL and writes
/// `.env`, so instance:show and instance:rename work afterwards.
#[test]
fn route_create_records_instance_domain_and_writes_app_url() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let i = dev_instance_without_route(&agent).await;

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "shop.orbit", "instance_id": i})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let route_id = res["data"]["input"]["route_id"].as_i64().unwrap();
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["app_url_written"], true, "{done}");

        assert_eq!(rdb::get(route_id).await.unwrap().unwrap().status, "active");
        let inst = idb::get(i).await.unwrap().unwrap();
        assert_eq!(inst.domain.as_deref(), Some("shop.orbit"));
        assert_eq!(app_url(&inst), "https://shop.orbit");

        let (status, shown) = call(&s, Method::GET, &format!("/api/v1/instances/{i}"), None).await;
        assert_eq!(status, StatusCode::OK, "{shown}");
        assert_eq!(shown["data"]["domain"], "shop.orbit");
        assert_eq!(shown["data"]["url"], "https://shop.orbit");

        let kinds: Vec<_> = agent.runs().iter().map(|run| run.kind.clone()).collect();
        assert_eq!(
            kinds,
            [
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT
            ]
        );
        assert_eq!(
            agent.runs()[1].params["set"],
            json!([{"key": "APP_URL", "value": "https://shop.orbit"}])
        );

        // instance:rename now sees the Route domain instead of 409 instance.rename_unsupported.
        let (status, rename_res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{i}/rename"),
            Some(json!({"domain": "store.orbit"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{rename_res}");
        let rename_done = finished(&s, rename_res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(rename_done["status"], "succeeded", "{rename_done}");
        assert_eq!(
            idb::get(i).await.unwrap().unwrap().domain.as_deref(),
            Some("store.orbit")
        );
    }));
}

/// If writing APP_URL fails during route:create, the Route is marked failed and withdrawn from
/// Caddy, and the Instance's domain and APP_URL are restored.
#[test]
fn route_create_rolls_back_when_app_url_write_fails() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(failing_env_write);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let i = dev_instance_without_route(&agent).await;

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "shop.orbit", "instance_id": i})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let route_id = res["data"]["input"]["route_id"].as_i64().unwrap();
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(done.to_string().contains("route.app_url_failed"), "{done}");

        assert_eq!(rdb::get(route_id).await.unwrap().unwrap().status, "failed");
        let inst = idb::get(i).await.unwrap().unwrap();
        assert_eq!(inst.domain, None);
        assert_eq!(inst.environment.get("APP_URL"), None);

        // The forward write may have reached `.env`, so the rollback removes its line (and fails the same way here).
        assert!(done.to_string().contains("failed too"), "{done}");
        let kinds: Vec<_> = agent.runs().iter().map(|run| run.kind.clone()).collect();
        assert_eq!(
            kinds,
            [
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT,
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT,
            ]
        );
    }));
}

/// A failed `route:create` for an active Instance (whether Caddy converge or APP_URL write failed)
/// leaves the Route `failed`, and `route:destroy` removes it so the Instance can take a new Route.
/// A `pending` Route of an active Instance (when no publication holds the node) can also be
/// destroyed, while an `active` Route of an active Instance is still refused.
#[test]
fn failed_route_create_for_active_instance_can_be_destroyed_and_recreated() {
    fn fail_shop_converge(kind: &str, params: &Value) -> Result<Value, String> {
        if kind == action::ROUTE_CADDY_CONVERGE
            && params["sites"]
                .as_array()
                .is_some_and(|s| s.iter().any(|site| site["domain"] == "shop.orbit"))
        {
            return Err("caddy validation failed".into());
        }
        Ok(json!({}))
    }

    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(fail_shop_converge);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let i = dev_instance_without_route(&agent).await;

        // 1. Initial route:create fails on Caddy converge -> Route is `failed`.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "shop.orbit", "instance_id": i})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let route_id = res["data"]["input"]["route_id"].as_i64().unwrap();
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(rdb::get(route_id).await.unwrap().unwrap().status, "failed");

        // 2. route:destroy removes the failed Route even though its Instance is active.
        let (status, res) = call(
            &s,
            Method::DELETE,
            &format!("/api/v1/routes/{route_id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(rdb::get(route_id).await.unwrap().is_none());

        // 3. A pending Route of an active Instance (with no running publication) can also go.
        let pending_id = route("pending.orbit", Some(i), "pending").await;
        let (status, res) = call(
            &s,
            Method::DELETE,
            &format!("/api/v1/routes/{pending_id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(rdb::get(pending_id).await.unwrap().is_none());

        // 4. The Instance and domain are free again: a new route:create succeeds.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "store.orbit", "instance_id": i})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let new_route_id = res["data"]["input"]["route_id"].as_i64().unwrap();
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            rdb::get(new_route_id).await.unwrap().unwrap().status,
            "active"
        );
        assert_eq!(
            idb::get(i).await.unwrap().unwrap().domain.as_deref(),
            Some("store.orbit")
        );

        // 5. Once active, route:destroy refuses to detach the active Instance's Route.
        for body in [None, Some(json!({"force": true}))] {
            let (status, res) = call(
                &s,
                Method::DELETE,
                &format!("/api/v1/routes/{new_route_id}"),
                body,
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{res}");
            assert_eq!(res["error"]["code"], "route.target_conflict");
        }
    }));
}

/// An identical `route:create` after a failed create restarts the same Route under the per-node
/// publication hold, re-runs converge and APP_URL sync, and activates it — also after a Gateway
/// restart and for custom proxy Routes.
#[test]
fn identical_route_create_restarts_failed_route_and_activates_it() {
    use std::sync::atomic::{AtomicBool, Ordering};

    static FAILING: AtomicBool = AtomicBool::new(true);
    fn maybe_fail(kind: &str, params: &Value) -> Result<Value, String> {
        if !FAILING.load(Ordering::SeqCst) {
            return Ok(json!({}));
        }
        if kind == action::INSTANCE_SYNC_ENVIRONMENT {
            return Err("instance.environment_write_failed: disk full".into());
        }
        if kind == action::ROUTE_CADDY_CONVERGE
            && params["sites"]
                .as_array()
                .is_some_and(|s| s.iter().any(|site| site["domain"] == "proxy.orbit"))
        {
            return Err("caddy reload failed".into());
        }
        Ok(json!({}))
    }

    FAILING.store(true, Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(maybe_fail);

    // Gateway #1: APP_URL write fails and rolls back, leaving the Route `failed`.
    let (inst_id, route_id, proxy_id) = {
        let app = crate::app::testing_on(&db_path, &key, Arc::clone(&agent));
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let s = state(&app).await;
            let i = dev_instance_without_route(&agent).await;

            // App Route fails during APP_URL write and rolls back to `failed`.
            let (status, res) = call(
                &s,
                Method::POST,
                "/api/v1/routes",
                Some(json!({"domain": "shop.orbit", "instance_id": i})),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            let r_id = res["data"]["input"]["route_id"].as_i64().unwrap();
            let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "failed", "{done}");
            assert_eq!(rdb::get(r_id).await.unwrap().unwrap().status, "failed");
            assert_eq!(idb::get(i).await.unwrap().unwrap().domain, None);

            // Custom proxy Route fails on converge -> `failed`.
            let (status, res) = call(
                &s,
                Method::POST,
                "/api/v1/routes",
                Some(json!({
                    "domain": "proxy.orbit",
                    "node": "prod",
                    "upstream": "http://10.0.0.9:8080",
                })),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            let p_id = res["data"]["input"]["route_id"].as_i64().unwrap();
            let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "failed", "{done}");
            assert_eq!(rdb::get(p_id).await.unwrap().unwrap().status, "failed");

            (i, r_id, p_id)
        }))
    };

    // Gateway #2 boots on the same SQLite DB after the node issue is resolved.
    let runs_before = agent.runs().len();
    FAILING.store(false, Ordering::SeqCst);
    let app2 = crate::app::testing_on(&db_path, &key, Arc::clone(&agent));
    laravel::testing::__run(app2.scope(async || {
        let s = state(&app2).await;
        db::record_heartbeat("prod", "0.1.0", Utc::now())
            .await
            .unwrap();

        // Hold the agent to prove the restarted create runs under the per-node publication hold.
        agent.hold(true);
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "shop.orbit", "instance_id": inst_id})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(
            res["data"]["input"]["route_id"].as_i64(),
            Some(route_id),
            "identical retry must restart the existing failed Route"
        );
        wait_pending(&agent, 1).await;

        // While the restarted create runs, another Route publication on the node is held.
        let (held_status, held_res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({
                "domain": "other.orbit",
                "node": "prod",
                "upstream": "http://10.0.0.9:8080",
            })),
        )
        .await;
        assert_eq!(held_status, StatusCode::CONFLICT, "{held_res}");
        assert_eq!(held_res["error"]["code"], "route.publication_held");

        s.bus.release_held();
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["app_url_written"], true, "{done}");

        assert_eq!(rdb::get(route_id).await.unwrap().unwrap().status, "active");
        let inst = idb::get(inst_id).await.unwrap().unwrap();
        assert_eq!(inst.domain.as_deref(), Some("shop.orbit"));
        assert_eq!(app_url(&inst), "https://shop.orbit");

        let all_runs = agent.runs();
        let restart_runs = &all_runs[runs_before..];
        let kinds: Vec<_> = restart_runs.iter().map(|run| run.kind.clone()).collect();
        assert_eq!(
            kinds,
            [
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT,
            ]
        );
        let sites = restart_runs[0].params["sites"].as_array().unwrap();
        assert!(
            sites.iter().any(|site| site["id"] == route_id),
            "restarted Route must be included in converge sites: {sites:?}"
        );

        // Identical retry of the failed custom proxy Route also restarts and activates it.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({
                "domain": "proxy.orbit",
                "node": "prod",
                "upstream": "http://10.0.0.9:8080/",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["input"]["route_id"].as_i64(), Some(proxy_id));
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(rdb::get(proxy_id).await.unwrap().unwrap().status, "active");
    }));
}

/// After a failed create, conflicting creates follow Orbit's rules: a different domain for the same
/// Instance refuses `route.target_conflict`, the same domain with different intent refuses
/// `route.retry_conflict` (same kind) or `route.domain_conflict` (different kind), and `target:set`
/// still refuses failed Routes until removed with `route:destroy`.
#[test]
fn different_route_create_after_failed_create_follows_orbit_rules() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let first = dev_instance_without_route(&agent).await;
        let project_id = idb::get(first).await.unwrap().unwrap().project_id;
        let second = second_dev_instance(project_id, "other", "10.253.0.21").await;
        let third = second_dev_instance(project_id, "third", "10.253.0.22").await;

        let failed_route = route("shop.orbit", Some(first), "failed").await;
        let active_route = route("third.orbit", Some(third), "active").await;

        // 1. Different domain for the same Instance -> 409 route.target_conflict (domain stays free).
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "store.orbit", "instance_id": first})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "route.target_conflict");
        assert!(!rdb::domain_taken("store.orbit", None).await.unwrap());

        // 2. Same domain, different publication -> 409 route.retry_conflict.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "shop.orbit", "publication": "public", "instance_id": first})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "route.retry_conflict");

        // 3. Same domain, different Instance -> 409 route.retry_conflict.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "shop.orbit", "instance_id": second})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "route.retry_conflict");

        // 4. Same domain, different kind (custom proxy vs app Route) -> 409 route.domain_conflict.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({
                "domain": "shop.orbit",
                "node": "prod",
                "upstream": "http://10.0.0.9:8080",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "route.domain_conflict");

        // 5. target:set refuses retargeting a failed Route, and refuses assigning an Instance that
        //    already holds a failed Route.
        let (status, res) = call(
            &s,
            Method::PUT,
            &format!("/api/v1/routes/{failed_route}/target"),
            Some(json!({"instance_id": second})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "route.target_conflict");

        idb::set_status(third, idb::status::FAILED, Utc::now())
            .await
            .unwrap();
        let (status, res) = call(
            &s,
            Method::PUT,
            &format!("/api/v1/routes/{active_route}/target"),
            Some(json!({"instance_id": first})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "route.target_conflict");

        // 6. Destroying the failed Route unblocks creating a different domain for `first`.
        let (status, res) = call(
            &s,
            Method::DELETE,
            &format!("/api/v1/routes/{failed_route}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "store.orbit", "instance_id": first})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            idb::get(first).await.unwrap().unwrap().domain.as_deref(),
            Some("store.orbit")
        );
    }));
}

#[test]
fn dev_server_destroy_respects_route_hold_keeps_row_on_failure_and_resumes_converge() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|kind, _| {
        Ok(match kind {
            action::PROCESS_DESTROY => json!({"removed": true}),
            _ => json!({}),
        })
    });
    let app = short_hold_wait(&dir, &key, &agent);
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let now = Utc::now();
        db::insert_node("dev", "10.0.0.8", &[], now).await.unwrap();
        db::set_role("dev", "app-dev", "active", now).await.unwrap();
        db::record_seal_key("dev", &agent.seal_key("dev"))
            .await
            .unwrap();
        db::record_heartbeat("dev", "0.1.0", now).await.unwrap();
        let inst =
            crate::api::instances::tests::instance_on("dev", "shop", "laravel-app", "active").await;
        idb::set_container(inst, "c1", "10.253.0.30", "main", "abc1234", now)
            .await
            .unwrap();
        let route_id = rdb::insert(
            &rdb::NewRoute {
                domain: "shop.orbit".into(),
                publication: "private".into(),
                node: "dev".into(),
                instance_id: Some(inst),
                web_root: None,
                upstream: None,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        rdb::set_status(route_id, "active", now).await.unwrap();
        let proc = db::processes::insert_process(
            &db::processes::NewProcess {
                node: "dev".into(),
                instance_id: Some(inst),
                project_process_id: None,
                name: "vp-dev".into(),
                runtime: "systemd".into(),
                spec: json!({
                    "command": ["vp", "dev", "--host=0.0.0.0", "--port=5173", "--strictPort", "--base=/__orbit/vite/"],
                    "preset": "vp-dev",
                    "preset_version": 1,
                })
                .as_object()
                .unwrap()
                .clone(),
                desired_state: "running".into(),
            },
            now,
        )
        .await
        .unwrap();
        db::processes::set_state(proc.id, "active", Some("running"), Some("active"), now)
            .await
            .unwrap();

        // (a) While another Route publication holds `dev`, process:destroy fails with
        //     route.publication_held, does not converge Caddy, and keeps the Process row for retry.
        let held = s.route_locks.claim(&["dev".into()]).unwrap();
        let (status, res) = call(
            &s,
            Method::DELETE,
            &format!("/api/v1/processes/{}", proc.id),
            Some(json!({"instance_id": inst})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(
            done["error"]
                .as_str()
                .unwrap_or("")
                .contains("route.publication_held"),
            "{done}"
        );
        assert!(
            !agent
                .runs()
                .iter()
                .any(|r| r.kind == action::ROUTE_CADDY_CONVERGE),
            "must not converge while route hold is taken"
        );
        let kept = db::processes::get_process(proc.id)
            .await
            .unwrap()
            .expect("process row kept until converge succeeds");
        assert_eq!(kept.status, "failed");
        assert_eq!(kept.desired_state, "stopped");
        drop(held);

        // (b) Simulate a Gateway restart after `forward.destroy_unit` committed, before converge:
        //     resume must converge without vite_upstream and delete the row without failing "not found".
        let op = crate::operations::record(
            "dev",
            crate::operations::kind::PROCESS_DESTROY,
            json!({"process": proc.id, "name": proc.name, "instance_id": inst}),
        )
        .await
        .unwrap();
        db::put_operation_step(
            op.id,
            "forward.destroy_unit",
            &json!({"out": {"removed": true}, "node": "dev", "converge": true}),
            Utc::now(),
        )
        .await
        .unwrap();
        // A running process.destroy holds `dev` only while its own converge runs.
        assert!(!rdb::has_running_publication("dev").await.unwrap());
        crate::operations::resume(&s).await.unwrap();
        let resumed = finished(&s, &op.id.to_string()).await;
        assert_eq!(resumed["status"], "succeeded", "{resumed}");
        let converges: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::ROUTE_CADDY_CONVERGE)
            .collect();
        assert_eq!(converges.len(), 1);
        let site = &converges[0].params["sites"][0];
        assert_eq!(site["domain"], "shop.orbit");
        assert!(
            site.get("vite_upstream").is_none(),
            "destroyed dev server must be dropped from Caddy: {site}"
        );
        assert!(db::processes::get_process(proc.id).await.unwrap().is_none());
    }));
}

#[test]
fn deploy_default_dev_server_converge_respects_route_hold_checkpoints_resume_and_omits_on_failure()
{
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    const FAIL_COMMIT: &str = "0000000000000000000000000000000000000000";
    let agent = Agent::new(|kind, params| {
        if kind == action::INSTANCE_DEPLOY {
            if params["commit"].as_str() == Some(FAIL_COMMIT) {
                return Err("deploy failed on agent".into());
            }
            return Ok(json!({
                "deployed": true,
                "commit": "0123456789abcdef0123456789abcdef01234567",
                "seed": {"snapshot": "seed-1"},
                "steps": [],
                "cleaned": false,
                "started": [],
                "phases": {},
            }));
        }
        Ok(json!({}))
    });
    let app = short_hold_wait(&dir, &key, &agent);
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let now = Utc::now();
        db::insert_node("dev", "10.0.0.8", &[], now).await.unwrap();
        db::set_role("dev", "app-dev", "active", now).await.unwrap();
        db::record_seal_key("dev", &agent.seal_key("dev"))
            .await
            .unwrap();
        db::record_heartbeat("dev", "0.1.0", now).await.unwrap();
        let inst =
            crate::api::instances::tests::instance_on("dev", "shop", "laravel-app", "active").await;
        let i = idb::get(inst).await.unwrap().unwrap();
        idb::set_container(inst, "c1", "10.253.0.30", "main", "abc1234", now)
            .await
            .unwrap();
        let route_id = rdb::insert(
            &rdb::NewRoute {
                domain: "shop.orbit".into(),
                publication: "private".into(),
                node: "dev".into(),
                instance_id: Some(inst),
                web_root: None,
                upstream: None,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        rdb::set_status(route_id, "active", now).await.unwrap();
        // Add a vp-dev Project process.
        db::projects::save_project_process(
            &db::projects::ProjectProcess {
                id: "pp-vp".into(),
                project_id: i.project_id,
                name: "vp-dev".into(),
                environments: vec!["development".into()],
                spec: json!({
                    "runtime": "systemd",
                    "preset": "vp-dev",
                    "preset_version": 1,
                    "command": ["vp", "dev", "--host=0.0.0.0", "--port=${ORBIT_DEV_SERVER_PORT}", "--strictPort", "--base=/__orbit/vite/"],
                })
                .as_object()
                .unwrap()
                .clone(),
            },
            now,
        )
        .await
        .unwrap();

        // Finding 6: a failed deploy that added a dev server leaves no creating/failed dev server
        // and converging the Route omits vite_upstream.
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{inst}/deploy"),
            Some(json!({"commit": FAIL_COMMIT})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(db::processes::dev_server_port(inst).await.unwrap(), None);
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes/converge",
            Some(json!({"node": "dev"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let first_converge = agent
            .runs()
            .into_iter()
            .find(|r| r.kind == action::ROUTE_CADDY_CONVERGE)
            .expect("route converge");
        assert!(
            first_converge.params["sites"][0].get("vite_upstream").is_none(),
            "failed deploy must not publish vite_upstream"
        );

        // (a) Succeed deploy on the agent while route_locks is held: deploy commits its checkpoint
        //     but refuses to converge while the hold is held.
        let held = s.route_locks.claim(&["dev".into()]).unwrap();
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{inst}/deploy"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let op_id = res["data"]["id"].as_str().unwrap().to_owned();
        let done = finished(&s, &op_id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(
            done["error"]
                .as_str()
                .unwrap_or("")
                .contains("route.publication_held"),
            "{done}"
        );
        drop(held);

        // (b) The retry deploys the same Processes, yet Caddy never got the dev server: it converges.
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{inst}/deploy"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let converges: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::ROUTE_CADDY_CONVERGE)
            .collect();
        assert_eq!(converges.len(), 2, "the retry must converge Caddy");
        assert_eq!(
            converges[1].params["sites"][0]["vite_upstream"],
            "http://10.253.0.30:5173"
        );

        // A deploy that changes nothing Caddy serves does not converge.
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{inst}/deploy"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            agent
                .runs()
                .iter()
                .filter(|r| r.kind == action::ROUTE_CADDY_CONVERGE)
                .count(),
            2
        );
        let deploy_runs_before = agent
            .runs()
            .iter()
            .filter(|r| r.kind == action::INSTANCE_DEPLOY)
            .count();

        // (c) Simulate a Gateway restart after `deploy.committed` committed with `needs_converge: true`
        //     (before finish_operation ran): resuming the Operation skips INSTANCE_DEPLOY and still
        //     runs ROUTE_CADDY_CONVERGE with vite_upstream!
        let resume_op = crate::operations::record(
            "dev",
            crate::operations::instances::DEPLOY,
            json!({"instance_id": inst, "commit": null, "origin": "manual"}),
        )
        .await
        .unwrap();
        db::put_operation_step(
            resume_op.id,
            "deploy.committed",
            &json!({
                "needs_converge": true,
                "result": {
                    "instance_id": inst,
                    "deployed": true,
                    "commit": "0123456789abcdef0123456789abcdef01234567",
                    "seed": "seed-1",
                    "steps": [],
                    "best_effort_steps": {},
                    "cleaned": false,
                    "processes_removed": [],
                    "phases": {},
                },
            }),
            Utc::now(),
        )
        .await
        .unwrap();
        // Caddy lost the dev server meanwhile (the resumed converge reads it again under the hold).
        db::sql("UPDATE routes SET published_vite = NULL, published_vite_known = 1")
            .unwrap()
            .update()
            .await
            .unwrap();
        assert!(!rdb::has_running_publication("dev").await.unwrap());
        crate::operations::resume(&s).await.unwrap();
        let resumed = finished(&s, &resume_op.id.to_string()).await;
        assert_eq!(resumed["status"], "succeeded", "{resumed}");
        let deploy_runs_after = agent
            .runs()
            .iter()
            .filter(|r| r.kind == action::INSTANCE_DEPLOY)
            .count();
        assert_eq!(
            deploy_runs_after, deploy_runs_before,
            "resumed deploy must not re-run INSTANCE_DEPLOY after deploy.committed"
        );
        let converges: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::ROUTE_CADDY_CONVERGE)
            .collect();
        assert_eq!(
            converges.len(),
            3,
            "resumed deploy must emit another ROUTE_CADDY_CONVERGE"
        );
        assert_eq!(
            converges[2].params["sites"][0]["vite_upstream"],
            "http://10.253.0.30:5173"
        );
    }));
}

#[test]
fn route_change_and_instance_rename_reproject_and_restart_dev_server_preset() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|kind, _| {
        Ok(match kind {
            action::PROCESS_CREATE => json!({"state": "active", "changed": true}),
            _ => json!({}),
        })
    });
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let now = Utc::now();
        db::insert_node("dev", "10.0.0.8", &[], now).await.unwrap();
        db::set_role("dev", "app-dev", "active", now).await.unwrap();
        db::record_seal_key("dev", &agent.seal_key("dev"))
            .await
            .unwrap();
        db::record_heartbeat("dev", "0.1.0", now).await.unwrap();
        let def =
            crate::api::instances::tests::instance_on("dev", "shop", "laravel-app", "active").await;
        let def_rec = idb::get(def).await.unwrap().unwrap();
        // Create a copy Instance with domain `feat-a.shop.orbit` and a `vite` preset Process.
        let copy = idb::insert(
            &idb::NewInstance {
                project_id: def_rec.project_id,
                node: "dev".into(),
                name: "feat-a".into(),
                branch: Some("feat-a".into()),
                root: None,
                domain: Some("feat-a.shop.orbit".into()),
                source_instance_id: Some(def),
                environment: serde_json::Map::new(),
            },
            now,
        )
        .await
        .unwrap();
        idb::set_status(copy.id, idb::status::ACTIVE, now)
            .await
            .unwrap();
        idb::set_container(copy.id, "c2", "10.253.0.31", "feat-a", "abc1234", now)
            .await
            .unwrap();
        let route_id = rdb::insert(
            &rdb::NewRoute {
                domain: "feat-a.shop.orbit".into(),
                publication: "private".into(),
                node: "dev".into(),
                instance_id: Some(copy.id),
                web_root: None,
                upstream: None,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        rdb::set_status(route_id, "active", now).await.unwrap();
        db::projects::save_project_process(
            &db::projects::ProjectProcess {
                id: "pp-vite".into(),
                project_id: def_rec.project_id,
                name: "vite".into(),
                environments: vec!["development".into()],
                spec: json!({
                    "runtime": "systemd",
                    "preset": "vite",
                    "preset_version": 1,
                    "command": crate::presets::definition_command("vite").unwrap(),
                })
                .as_object()
                .unwrap()
                .clone(),
            },
            now,
        )
        .await
        .unwrap();
        let copy_rec = idb::get(copy.id).await.unwrap().unwrap();
        let proj = db::projects::get_project_by_id(def_rec.project_id)
            .await
            .unwrap()
            .unwrap();
        let plan = crate::operations::processes::plan_instance_processes(
            &crate::operations::processes::InstanceTarget {
                instance_id: copy_rec.id,
                node: "dev".into(),
                project_id: proj.id,
                role: crate::operations::processes::InstanceRole::Copy,
                application: "/srv/workspace".into(),
                route_domain: Some("feat-a.shop.orbit".into()),
                route_domains: vec!["feat-a.shop.orbit".into()],
                clone_source: None,
                for_create: false,
            },
        )
        .await
        .unwrap();
        crate::operations::processes::apply_instance_plan(&plan, &json!([]))
            .await
            .unwrap();
        let vite_id = plan.records[0].id;
        let before = db::processes::get_process(vite_id).await.unwrap().unwrap();
        assert!(
            before.spec.get("environment").is_none(),
            "the stored spec keeps no projected key"
        );

        // Rename the copy Instance from `feat-a.shop.orbit` to `feat-b.shop.orbit`.
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{}/rename", copy.id),
            Some(json!({"domain": "feat-b.shop.orbit"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        // The agent's PROCESS_CREATE order renders `feat-b.shop.orbit` (no stale `feat-a.shop.orbit`), omits
        // environment_file, and unsets VITE_DEV_SERVER_CERT/KEY; the stored spec is unchanged.
        let after = db::processes::get_process(vite_id).await.unwrap().unwrap();
        assert_eq!(after.spec, before.spec);
        let rendered = agent
            .runs()
            .into_iter()
            .find(|r| r.kind == action::PROCESS_CREATE)
            .expect("a PROCESS_CREATE order")
            .params;
        let env = &rendered["environment"];
        assert_eq!(
            env["__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS"],
            "feat-b.shop.orbit"
        );
        assert_eq!(
            env["DEV_SERVER_ORIGIN"],
            "https://feat-b.shop.orbit/__orbit/vite"
        );
        assert_eq!(env["VITE_APP_URL"], "https://feat-b.shop.orbit");
        assert_eq!(env["ORBIT_DEV_SERVER_HOST"], "feat-b.shop.orbit");
        assert_eq!(
            env["ORBIT_DEV_SERVER_ORIGIN"],
            "https://feat-b.shop.orbit/__orbit/vite"
        );
        let creates: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::PROCESS_CREATE)
            .collect();
        assert_eq!(
            creates.len(),
            1,
            "rename must restart the dev-server preset"
        );
        assert_eq!(creates[0].params["process_id"], vite_id);
        assert_eq!(creates[0].params["start"], true);
        assert_eq!(
            creates[0].params["environment"]["__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS"],
            "feat-b.shop.orbit"
        );
        assert!(creates[0].params.get("environment_file").is_none());
        assert_eq!(
            creates[0].params["unset_environment"],
            json!(["VITE_DEV_SERVER_CERT", "VITE_DEV_SERVER_KEY"])
        );
    }));
}
