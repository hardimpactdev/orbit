//! Route publication against an agent that answers every order: which Routes a node's converge sends.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use chrono::Utc;

use laravel::crypt::{Cipher, Encrypter};
use orbit_proto::action;
use serde_json::{Value, json};

use crate::api::tests::{call, finished, state};
use crate::bus::fake::Agent;
use crate::db::{self, instances as idb, routes as rdb};

use orbit_hub_test_support::online_node;
use orbit_hub_test_support::routes::{
    answer, dev_instance_with_route, dev_instance_without_route, second_dev_instance,
};
/// instance:rename of a domain goes through route:update, so it refuses an own Route that is not active, as
/// route:update does, and leaves the Instance, its Route and its `.env` as they were.
#[test]
fn a_rename_refuses_an_own_route_that_is_not_active() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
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

/// A deploy holds no Route of its node: while the agent still deploys, an Instance create with a
/// Route and a Route converge on the same node are admitted.
#[test]
fn a_long_deploy_holds_no_route_on_its_node() {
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
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        online_node(&agent, "dev", &["app-dev"]).await;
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

/// A Route change and an Operation on an Instance it touches hold each other: route:create, route:update, target:set
/// (on the new and on the previous Instance) and route:destroy refuse while a deploy or another Instance Operation
/// runs, and a deploy refuses while a Route change of its Instance runs.
#[test]
fn route_changes_and_instance_operations_hold_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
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

/// Creating a Route for an Instance without a domain sets instances.domain and APP_URL and writes
/// `.env`, so instance:show and instance:rename work afterwards.
#[test]
fn route_create_records_instance_domain_and_writes_app_url() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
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
                action::INSTANCE_SYNC_ENVIRONMENT,
                action::INSTANCE_DEV_ENV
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

/// A rename rewrites the awake container's instance.env and restarts its dev server, without rendering a unit; a
/// sleeping container gets the file on its wake, before visitors reach it.
#[test]
fn a_rename_rewrites_instance_env_and_a_sleeping_instance_gets_it_on_wake() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|kind, params| match kind {
        action::PROCESS_CREATE => Ok(json!({"state": "active", "changed": true})),
        _ => answer(kind, params),
    });
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let now = Utc::now();
        db::insert_node("dev", "10.0.0.8", &[], now).await.unwrap();
        db::set_role("dev", "app-dev", "active", now).await.unwrap();
        db::record_seal_key("dev", &agent.seal_key("dev"))
            .await
            .unwrap();
        crate::presence::test_seen("dev", "0.1.0", now)
            .await
            .unwrap();
        let def = orbit_hub_test_support::instance_on("dev", "shop", "laravel-app", "active").await;
        let def_rec = idb::get(def).await.unwrap().unwrap();
        // Create a copy Instance with domain `feat-a.shop.orbit` and a `vite` preset Process.
        let copy = idb::insert(
            &idb::NewInstance {
                project_id: def_rec.project_id,
                node: "dev".into(),
                worker_node: None,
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

        // The unit stays as it is: the container's instance.env names the new domain, and the vite preset restarts.
        let after = db::processes::get_process(vite_id).await.unwrap().unwrap();
        assert_eq!(after.spec, before.spec);
        assert!(
            !agent
                .runs()
                .iter()
                .any(|r| r.kind == action::PROCESS_CREATE),
            "a domain change renders no unit"
        );
        let dev_envs: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::INSTANCE_DEV_ENV)
            .collect();
        assert_eq!(dev_envs.len(), 1);
        assert_eq!(
            dev_envs[0].params,
            json!({"instance_id": copy.id, "domain": "feat-b.shop.orbit",
                   "dev_servers": [{"process_id": vite_id, "name": "vite"}]})
        );

        // Asleep, a rename still sends the file: the node keeps it for the next wake, also a wake on a visit, which
        // runs without the Hub. A wake through the Hub carries it too.
        idb::set_power(copy.id, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{}/rename", copy.id),
            Some(json!({"domain": "feat-c.shop.orbit"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let count = |kind: &str| agent.runs().iter().filter(|r| r.kind == kind).count();
        assert_eq!(count(action::INSTANCE_DEV_ENV), 2);
        let pending = agent
            .runs()
            .into_iter()
            .rfind(|r| r.kind == action::INSTANCE_DEV_ENV)
            .unwrap();
        assert_eq!(pending.params["domain"], "feat-c.shop.orbit");
        assert_eq!(pending.params["app_url"]["domain"], "feat-c.shop.orbit");
        assert!(
            pending.params["app_url"]["application"]
                .as_str()
                .unwrap()
                .starts_with("/srv/workspace")
        );
        let renamed = idb::get(copy.id).await.unwrap().unwrap();
        assert_eq!(renamed.environment["APP_URL"], "https://feat-c.shop.orbit");
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{}/wake", copy.id),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let wake = agent
            .runs()
            .into_iter()
            .find(|r| r.kind == action::INSTANCE_WAKE)
            .expect("an instance.wake order");
        assert_eq!(
            wake.params["dev_env"],
            json!({"domain": "feat-c.shop.orbit",
                   "dev_servers": [{"process_id": vite_id, "name": "vite"}]})
        );
        assert_eq!(count(action::INSTANCE_DEV_ENV), 2);
    }));
}

fn instance_agent_answer(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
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
        _ => answer(kind, params),
    }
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

fn app_url(i: &idb::Instance) -> &Value {
    &i.environment["APP_URL"]
}

#[laravel::test(app = crate::app::testing)]
async fn create_and_update_refuse_reserved_hostnames_wildcards_and_single_labels(
    app: laravel::Application,
) {
    let s = state(&app).await;
    db::insert_node("web", "h", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    db::set_role("web", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    crate::presence::test_heartbeat("web", Utc::now())
        .await
        .unwrap();
    let proxy = |domain: &str| json!({"domain": domain, "node": "web", "upstream": "http://127.0.0.1:9000"});
    let post_route = async |s: &orbit_hub_test_support::TestState, body: Value| {
        call(s, Method::POST, "/api/v1/routes", Some(body)).await
    };
    for reserved in [
        "gateway.orbit",
        "Hub.Orbit",
        "hub.orbit",
        "metrics.orbit",
        "reverb.orbit",
        "analytics.orbit",
    ] {
        let (status, res) = post_route(&s, proxy(reserved)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{reserved}: {res}");
        assert_eq!(res["error"]["code"], "route.domain_conflict", "{reserved}");
        let (status, res) = post_route(
            &s,
            json!({"domain": reserved, "publication": "public", "node": "web", "upstream": "http://127.0.0.1:9000"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "public {reserved}: {res}");
        assert_eq!(res["error"]["code"], "route.domain_conflict", "{reserved}");
    }
    for (body, label) in [
        (proxy("*.orbit"), "bare-tld wildcard"),
        (proxy("*.a.orbit"), "private wildcard"),
        (
            json!({"domain": "localhost", "publication": "public", "node": "web", "upstream": "http://127.0.0.1:9000"}),
            "single-label public",
        ),
        (
            json!({"domain": "*.com", "publication": "public", "node": "web", "upstream": "http://127.0.0.1:9000"}),
            "public wildcard",
        ),
    ] {
        let (status, res) = post_route(&s, body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{label}: {res}");
        assert_eq!(res["error"]["code"], "validation.failed", "{label}");
    }
    // route:update enforces the same reserved and syntax rules.
    let id = rdb::insert(
        &rdb::NewRoute {
            domain: "a.orbit".into(),
            publication: "private".into(),
            node: "web".into(),
            instance_id: None,
            web_root: None,
            upstream: Some("http://127.0.0.1:9000".into()),
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    let uri = format!("/api/v1/routes/{id}");
    for reserved in [
        "gateway.orbit",
        "hub.orbit",
        "metrics.orbit",
        "reverb.orbit",
        "analytics.orbit",
    ] {
        let (status, res) = call(&s, Method::PATCH, &uri, Some(json!({"domain": reserved}))).await;
        assert_eq!(status, StatusCode::CONFLICT, "update {reserved}: {res}");
        assert_eq!(res["error"]["code"], "route.domain_conflict", "{reserved}");
    }
    for body in [
        json!({"domain": "*.orbit"}),
        json!({"domain": "*.a.orbit"}),
        json!({"domain": "localhost", "publication": "public"}),
        json!({"domain": "*.com", "publication": "public"}),
    ] {
        let (status, res) = call(&s, Method::PATCH, &uri, Some(body.clone())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {res}");
        assert_eq!(res["error"]["code"], "validation.failed", "{body}");
    }
}

/// A route:update whose domain another Route takes before it commits (a Mailpit Route moves to it, outside the update's
/// reservation) fails `route.domain_conflict` and withdraws what it published: the node renders the previous Route
/// again, and the Instance keeps its previous domain and `APP_URL`.
#[test]
fn an_update_that_loses_its_domain_at_commit_withdraws_its_candidate() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (i, r) = dev_instance_with_route(&agent).await;
        let mailpit = rdb::insert_mailpit(
            &rdb::NewRoute {
                domain: "mail.orbit".into(),
                publication: "private".into(),
                node: "prod".into(),
                instance_id: None,
                web_root: None,
                upstream: Some("http://10.0.0.9:8025".into()),
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        agent.hold_kind(action::ROUTE_CADDY_CONVERGE);
        let (status, res) = call(
            &s,
            Method::PATCH,
            &format!("/api/v1/routes/{r}"),
            Some(json!({"domain": "store.orbit"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        agent.wait_for_held_receipt().await;
        let mut taken = rdb::get(mailpit).await.unwrap().unwrap();
        taken.domain = "store.orbit".into();
        rdb::activate_mailpit(&taken, Utc::now()).await.unwrap();
        s.bus.release_held();

        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(done["error_code"], "route.domain_conflict", "{done}");
        assert_eq!(rdb::get(r).await.unwrap().unwrap().domain, "shop.orbit");
        let inst = idb::get(i).await.unwrap().unwrap();
        assert_eq!(inst.domain.as_deref(), Some("shop.orbit"));
        assert_eq!(app_url(&inst), "https://shop.orbit");
        let runs = agent.runs();
        let withdraw = runs
            .iter()
            .rfind(|run| run.kind == action::ROUTE_CADDY_CONVERGE)
            .expect("a converge after the conflict");
        assert!(withdraw.order.ends_with("withdraw"), "{}", withdraw.order);
        let sites = withdraw.params["sites"].as_array().unwrap();
        assert!(
            sites
                .iter()
                .any(|site| site["id"] == r && site["domain"] == "shop.orbit"),
            "the previous Route is rendered again: {sites:?}"
        );
    }));
}

/// A Hub restart while the create waits for its strict node: the resumed create asks again before anything goes to Caddy. It goes
/// live when the node admits everyone, and leaves no site and no way behind when an operator closed one by then.
#[test]
fn a_resumed_create_asks_for_the_web_ports_again() {
    use crate::locks::{Key, ResourceKind};
    use laravel::crypt::{Cipher, Encrypter};
    use orbit_hub_core::firewall::{exposures::refresh, fake};
    use orbit_proto::firewall::exposure::Zone;

    for denied in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let agent = Agent::new(|kind, _| match kind {
            action::INSTANCE_CREATE => Ok(json!({
                "container": "instance-1", "address": "10.253.0.21", "branch": "main",
                "commit": "1111111111111111111111111111111111111111", "container_from": "image",
                "seed": {"snapshot": "seed-1"}, "steps": [], "units": [], "started": [],
                "conn": {"environment_id": "env-1"}, "mail": {}, "phases": {},
            })),
            action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS => Ok(json!({"installed": []})),
            _ => Ok(json!({})),
        });
        // Every site that Caddy was sent.
        let sites = || {
            let runs = agent.runs().into_iter();
            let sent = runs.filter(|run| run.kind == action::ROUTE_CADDY_CONVERGE);
            sent.flat_map(|run| run.params["sites"].as_array().cloned().unwrap())
                .map(|site| site["domain"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let first = crate::app::testing_on(&path, &key, agent.clone());
        let id = laravel::testing::__run(first.scope(async || {
            crate::app::migrate().await.unwrap();
            let s = state(&first).await;
            let now = Utc::now();
            db::insert_node("dev", "10.9.0.5", &["app-dev".into()], now)
                .await
                .unwrap();
            db::set_role("dev", "app-dev", "active", now).await.unwrap();
            db::set_nats_key("dev", "synthetic-dev").await.unwrap();
            db::record_seal_key("dev", &agent.seal_key("dev"))
                .await
                .unwrap();
            agent.keep_firewall("dev", fake::Node::default());
            fake::announce_strict(&s, "dev").await;
            crate::presence::test_seen("dev", "0.1.0", now)
                .await
                .unwrap();
            refresh(&s).await;
            let project = json!({"slug": "shop", "type": "laravel-app", "default_branch": "main",
                "repository_url": "https://github.com/acme/shop.git", "root": "public"});
            let (status, res) = call(&s, Method::POST, "/api/v1/projects", Some(project)).await;
            assert_eq!(status, StatusCode::CREATED, "{res}");
            let lock = Key::new(ResourceKind::FirewallSend, "dev");
            let busy = s.locks.claim([lock], None).await.unwrap();
            let body = json!({"project": "shop", "node": "dev", "name": "default",
                "domain": "shop.example.test"});
            let (status, res) = call(&s, Method::POST, "/api/v1/instances", Some(body)).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            let id = res["data"]["id"].as_str().unwrap().to_owned();
            // Its own send claim on the node says that it got as far as the way to the site.
            let send = Key::new(ResourceKind::RouteSend, "dev");
            for _ in 0..1000 {
                if s.locks.held(&send) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert!(s.locks.held(&send));
            std::mem::forget(busy);
            id
        }));
        drop(first);
        assert_eq!(sites(), [""; 0]);

        let second = crate::app::testing_on(&path, &key, agent.clone());
        laravel::testing::__run(second.scope(async || {
            let s = state(&second).await;
            if denied {
                let rule = db::firewall::NewRule {
                    node: "dev",
                    action: "deny",
                    port: "443",
                    protocol: "udp",
                    source: "any",
                    label: None,
                };
                db::firewall::insert(&rule, Utc::now()).await.unwrap();
                db::sql("UPDATE firewall_rules SET status = 'active', held = 1")
                    .unwrap()
                    .statement()
                    .await
                    .unwrap();
            }
            crate::presence::test_seen("dev", "0.1.0", Utc::now())
                .await
                .unwrap();
            fake::announce_strict(&s, "dev").await;
            crate::operations::resume(&s).await.unwrap();
            let done = finished(&s, &id).await;
            let route = rdb::by_domain("shop.example.test").await.unwrap().unwrap();
            if denied {
                assert_eq!(done["error_code"], "firewall.path_not_open", "{done}");
                assert!(done["error"].as_str().unwrap().contains("denies 443/udp"));
                assert_eq!(route.status, "failed");
                assert_eq!(sites(), [""; 0]);
            } else {
                assert_eq!(done["status"], "succeeded", "{done}");
                assert_eq!(route.status, "active");
                assert_eq!(sites(), ["shop.example.test"]);
            }
            assert_eq!(db::held_paths::list().await.unwrap(), []);
            refresh(&s).await;
            let held = agent.firewall("dev", |f| f.held.clone()).unwrap();
            let public = held.exposures.iter().any(|e| e.zone == Zone::Wan);
            assert_eq!(public, !denied);
        }));
    }
}
