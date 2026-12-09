//! Synthetic production shapes through the real Gateway router and encrypted SQLite store.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use axum::{
    extract::{ConnectInfo, Request},
    http::Method,
    middleware::{self, Next},
};
use chrono::Utc;
use laravel::Application;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle};

use super::{ApplyMode, Http, Plan, apply, options};
use crate::{
    api::tests::SERVING_IP,
    db::{self, instances as idb, node_services, processes, projects, schedules, steps},
    import::SKIPPED_PROJECT,
    operations::{instances::render_env, schedules::record_for_production},
};

const APP_KEY: &str = "base64:fixture-application-key";
const APP_SECRET: &str = "fixture-secret # value";
const PROCESS_SECRET: &str = "fixture-process-secret";
const CLONE_KEY: &str = "base64:generated-clone-key";

#[derive(Deserialize)]
struct Shape {
    slug: String,
    instance: String,
    node: String,
    branch: String,
    shared_paths: Vec<String>,
    never_sleep: Option<bool>,
    steps: Vec<String>,
    processes: Vec<String>,
    schedules: Vec<String>,
    service: Option<String>,
    port: Option<u16>,
}

fn shape_plan(shape: &Shape) -> Value {
    let deploy_steps: Vec<_> = shape.steps.iter().map(|name| json!({
        "name": name, "phase": if name == "warm" { steps::phase::AFTER } else { steps::phase::BEFORE },
        "command": format!("fixture deploy {name}"), "timeout_seconds": 60, "required": name != "warm",
    })).collect();
    let schedule_defs: Vec<_> = shape.schedules.iter().map(|name| json!({
        "name": name, "environments": ["production"], "spec": {
            "command": format!("php artisan fixture:{name}"), "calendar": "*-*-* *:*:00", "timeout_seconds": 45,
        },
    })).collect();
    let process_defs: Vec<_> = shape
        .processes
        .iter()
        .map(|name| {
            let spec = if name == "worker" {
                json!({"runtime": "docker", "image": "fixture/worker:1", "command": ["worker"],
                    "environment": {"WORKER_SECRET": PROCESS_SECRET}})
            } else {
                json!({"runtime": "systemd", "command": ["/usr/bin/php", "artisan", "queue:work"],
                    "restart_on_deploy": true})
            };
            json!({"name": name, "environments": ["production"], "spec": spec})
        })
        .collect();
    let services: Vec<_> = shape
        .service
        .iter()
        .map(|name| {
            json!({
                "node": "services", "process": name, "port": shape.port,
                "host_env_key": "POWERSYNC_HOST", "port_env_key": "POWERSYNC_PORT",
            })
        })
        .collect();

    json!({
        "slug": shape.slug,
        "project": {"slug": shape.slug, "name": shape.slug, "type": "laravel-app",
            "repository_url": format!("https://github.com/acme/{}.git", shape.slug),
            "default_branch": "main", "root": "public", "source_access": "github_app"},
        "default": {"mode": "fresh", "domains": []},
        "setup_steps": [], "dev_deploy_steps": [], "processes": process_defs, "gaps": [],
        "production": {"instance": shape.instance, "node": shape.node, "branch": shape.branch,
            "shared_paths": shape.shared_paths, "never_sleep": shape.never_sleep,
            "deploy_steps": deploy_steps, "schedules": schedule_defs, "node_services": services},
    })
}

fn write_plan(dir: &Path, entries: &[Value]) -> PathBuf {
    let path = dir.join("plan.json");
    let plan = json!({"read_at": Utc::now(), "projects": entries});
    std::fs::write(&path, serde_json::to_vec(&plan).unwrap()).unwrap();
    path
}

type Requests = Arc<Mutex<Vec<(Method, String)>>>;

async fn serve_app(app: Application, requests: Requests) -> (Http, JoinHandle<()>) {
    let router = app.into_router().layer(middleware::from_fn(
        move |mut request: Request, next: Next| {
            requests
                .lock()
                .unwrap()
                .push((request.method().clone(), request.uri().path().into()));
            request
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from((SERVING_IP, 0))));
            next.run(request)
        },
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}/api/v1", listener.local_addr().unwrap());
    (
        Http::new(&api, None).unwrap(),
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        }),
    )
}

async fn prepare_clone(shape: &Shape) -> idb::Instance {
    let project = projects::get_project(&shape.slug).await.unwrap().unwrap();
    let insert = |name: String| idb::NewInstance {
        project_id: project.id,
        node: shape.node.clone(),
        name,
        branch: Some("main".into()),
        root: None,
        domain: None,
        source_instance_id: None,
        environment: json!({"APP_KEY": CLONE_KEY, "DESTINATION_ONLY": "keep"})
            .as_object()
            .unwrap()
            .clone(),
    };
    let candidate = idb::insert(&insert("default".into()), Utc::now())
        .await
        .unwrap();
    let clone = idb::insert(&insert(shape.instance.clone()), Utc::now())
        .await
        .unwrap();
    idb::set_production(clone.id, candidate.id, "main", super::COMMIT, Utc::now())
        .await
        .unwrap();
    idb::set_status(clone.id, idb::status::ACTIVE, Utc::now())
        .await
        .unwrap();
    let clone = idb::get(clone.id).await.unwrap().unwrap();
    record_for_production(&clone, &project).await.unwrap();
    clone
}

async fn prepare_service(name: &str, port: u16) -> i64 {
    let p = processes::insert_process(
        &processes::NewProcess {
            node: "services".into(),
            instance_id: None,
            project_process_id: None,
            name: name.into(),
            runtime: "docker".into(),
            desired_state: "running".into(),
            spec: json!({"image": "fixture-powersync", "ports": [format!("10.44.0.71:{port}:80")]})
                .as_object()
                .unwrap()
                .clone(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    db::sql("UPDATE processes SET status = 'active' WHERE id = ?1")
        .unwrap()
        .bind(p.id)
        .statement()
        .await
        .unwrap();
    p.id
}

async fn ciphertext(instance: i64, key: &str) -> String {
    db::sql("SELECT value FROM instance_environment WHERE instance_id = ?1 AND key = ?2")
        .unwrap()
        .bind(instance)
        .bind(key)
        .scalar()
        .await
        .unwrap()
        .unwrap()
}

#[laravel::test(app = crate::app::testing)]
async fn six_production_shapes_import_without_node_actions_and_retry_idempotently(
    app: Application,
) {
    let shapes: Vec<Shape> = include_str!("../fixtures/slice6.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(shapes.len(), 6);
    let mut entries: Vec<_> = shapes.iter().map(shape_plan).collect();
    let mut retired = entries[0].clone();
    retired["slug"] = json!(SKIPPED_PROJECT);
    retired["project"]["slug"] = json!(SKIPPED_PROJECT);
    retired["production"]["branch"] = json!("");
    entries.push(retired);
    // A development-only placeholder must not block importing the Project's production processes.
    entries[0]["processes"] = json!([{"name":"dev","environments":["development"],
        "spec":{"runtime":"systemd","command":["node"],"environment":{"TOKEN":"[REDACTED]"}}}]);
    let temp = tempfile::tempdir().unwrap();
    let path = write_plan(temp.path(), &entries);
    let plan = Plan::open(&path).unwrap();
    let requests = Requests::default();
    let (http, server) = serve_app(app.clone(), requests.clone()).await;
    for node in ["app-prod", "services"] {
        db::insert_node(node, node, &[], Utc::now()).await.unwrap();
    }
    db::access::set_address("services", Some("10.44.0.71"))
        .await
        .unwrap();
    let powersync_mealou = prepare_service("powersync-mealou", 8080).await;
    let powersync_hauzer = prepare_service("powersync-hauzer", 8081).await;

    let mut dry = options(temp.path(), ApplyMode::Dry);
    dry.node = "";
    dry.suffix = "";
    apply::run(&http, &plan, dry).await.unwrap();
    assert!(
        requests
            .lock()
            .unwrap()
            .iter()
            .all(|(m, _)| *m == Method::GET)
    );

    apply::run(&http, &plan, options(temp.path(), ApplyMode::Records))
        .await
        .unwrap();
    let mut ids = Vec::new();
    for shape in &shapes {
        let clone = prepare_clone(shape).await;
        if shape.slug == "mealou" {
            // A retry arriving after an existing step still inserts predecessors in source order.
            steps::save_deploy_steps(
                clone.id,
                &[steps::DeployStep {
                    name: "migrate".into(),
                    phase: steps::phase::BEFORE.into(),
                    command: "fixture deploy migrate".into(),
                    timeout_seconds: 60,
                    required: true,
                }],
            )
            .await
            .unwrap();
        }
        ids.push(clone.id);
    }
    apply::run(&http, &plan, options(temp.path(), ApplyMode::Real))
        .await
        .unwrap();
    requests.lock().unwrap().clear();
    apply::run(&http, &plan, options(temp.path(), ApplyMode::Real))
        .await
        .unwrap();
    {
        let received = requests.lock().unwrap();
        let sleep_overrides: Vec<_> = shapes
            .iter()
            .zip(&ids)
            .filter(|(shape, _)| shape.never_sleep.is_some())
            .map(|(_, id)| format!("/api/v1/instances/{id}"))
            .collect();
        assert!(received.iter().all(|(method, path)| *method == Method::GET
            || (*method == Method::POST && path == "/api/v1/projects")
            || (*method == Method::PATCH && sleep_overrides.contains(path))));
        assert!(
            received
                .iter()
                .all(|(_, path)| !path.contains(SKIPPED_PROJECT))
        );
    }
    assert!(
        projects::get_project(SKIPPED_PROJECT)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        projects::get_project_process(
            projects::get_project(&shapes[0].slug)
                .await
                .unwrap()
                .unwrap()
                .id,
            "dev",
        )
        .await
        .unwrap()
        .is_none()
    );

    let dotenv = temp.path().join(".env");
    std::fs::write(&dotenv, format!(
        "# synthetic\nexport APP_KEY='{APP_KEY}'\nAPP_KEY=\"{APP_KEY}\"\nPRIVATE=\"{APP_SECRET}\"\nALIAS=\"${{PRIVATE}}\"\n"
    )).unwrap();
    let plan_text = std::fs::read_to_string(path).unwrap();
    assert!(!plan_text.contains(APP_KEY) && !plan_text.contains(APP_SECRET));
    for (shape, id) in shapes.iter().zip(ids) {
        let settings = plan
            .selected(std::slice::from_ref(&shape.slug))
            .next()
            .unwrap()
            .production
            .as_ref()
            .unwrap();
        assert_eq!(
            settings
                .import_environment(&shape.slug, &dotenv)
                .await
                .unwrap(),
            3
        );
        let key_cipher = ciphertext(id, "APP_KEY").await;
        let secret_cipher = ciphertext(id, "PRIVATE").await;
        assert!(!key_cipher.contains(APP_KEY) && !secret_cipher.contains(APP_SECRET));
        assert_eq!(
            settings
                .import_environment(&shape.slug, &dotenv)
                .await
                .unwrap(),
            0
        );
        assert_eq!(ciphertext(id, "APP_KEY").await, key_cipher);
        assert_eq!(ciphertext(id, "PRIVATE").await, secret_cipher);

        let stored = idb::get(id).await.unwrap().unwrap();
        assert_eq!(
            stored.deployment_branch.as_deref(),
            Some(shape.branch.as_str()),
            "{}",
            shape.slug
        );
        assert_eq!(
            stored.shared_paths.as_deref(),
            Some(shape.shared_paths.as_slice()),
            "{}",
            shape.slug
        );
        assert_eq!(
            stored.never_sleep,
            shape.never_sleep.unwrap_or(shape.service.is_some()),
            "{}",
            shape.slug
        );
        assert!(!stored.auto_deploy.enabled && stored.release_live.is_none());
        assert_eq!(stored.environment["APP_KEY"], APP_KEY);
        assert_eq!(stored.environment["PRIVATE"], APP_SECRET);
        assert_eq!(stored.environment["ALIAS"], APP_SECRET);
        assert_eq!(stored.environment["DESTINATION_ONLY"], "keep");
        assert_eq!(
            render_env(&stored.environment)
                .lines()
                .filter(|l| l.starts_with("APP_KEY="))
                .count(),
            1
        );
        assert!(!serde_json::to_string(&stored).unwrap().contains(APP_KEY));

        let actual_steps = steps::deploy_steps(id).await.unwrap();
        assert_eq!(
            actual_steps
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            shape.steps
        );
        for step in &actual_steps {
            assert_eq!(step.command, format!("fixture deploy {}", step.name));
            assert_eq!(step.required, step.name != "warm");
        }
        for name in &shape.processes {
            let p = projects::get_project_process(stored.project_id, name)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(p.environments, ["production"]);
            if name == "worker" {
                assert_eq!(p.spec["environment"]["WORKER_SECRET"], PROCESS_SECRET);
                let raw: String = db::sql("SELECT spec FROM project_processes WHERE id = ?1")
                    .unwrap()
                    .bind(&p.id)
                    .scalar()
                    .await
                    .unwrap()
                    .unwrap();
                assert!(!raw.contains(PROCESS_SECRET));
                let view: super::super::http::Data<Value> = http
                    .get(&["projects", &shape.slug, "processes", &p.id])
                    .await
                    .unwrap();
                assert_eq!(
                    view.data["spec"]["environment"]["WORKER_SECRET"],
                    "[REDACTED]"
                );
            } else {
                assert_eq!(
                    p.spec["command"],
                    json!(["/usr/bin/php", "artisan", "queue:work"])
                );
            }
        }
        let copies = schedules::for_instance(id).await.unwrap();
        let mut schedule_names: Vec<_> = copies.iter().map(|s| s.name.as_str()).collect();
        schedule_names.sort_unstable();
        let mut expected = shape.schedules.clone();
        expected.sort_unstable();
        assert_eq!(schedule_names, expected);
        for schedule in copies {
            assert!(schedule.project_schedule_id.is_some());
            assert_eq!(schedule.desired_timer_state, "disabled");
            assert_eq!(schedule.calendar, "*-*-* *:*:00");
            assert_eq!(
                schedule.command,
                format!("php artisan fixture:{}", schedule.name)
            );
            assert_eq!(schedule.timeout_seconds, 45);
        }
        let attached = node_services::list(id).await.unwrap();
        if let Some(port) = shape.port {
            assert_eq!(attached.len(), 1);
            assert_eq!(attached[0].port, port);
            assert_eq!(
                attached[0].process_id,
                if port == 8080 {
                    powersync_mealou
                } else {
                    powersync_hauzer
                }
            );
            assert_eq!(attached[0].host_env_key, "POWERSYNC_HOST");
        } else {
            assert!(attached.is_empty());
        }
    }
    assert!(db::running_operations().await.unwrap().is_empty());
    let operations: i64 = db::sql("SELECT count(*) FROM operations")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(operations, 0);
    server.abort();
}

#[laravel::test(app = crate::app::testing)]
async fn invalid_secrets_and_an_already_released_target_leave_records_alone(app: Application) {
    let shape: Shape = serde_json::from_str(
        include_str!("../fixtures/slice6.jsonl")
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let mut entry = shape_plan(&shape);
    entry["processes"] = json!([{"name":"queue","environments":["production"],
        "spec":{"runtime":"systemd","command":["php"],"environment":{"TOKEN":"[REDACTED]"}}}]);
    let plan_path = write_plan(temp.path(), &[entry]);
    let plan = Plan::open(&plan_path).unwrap();
    let requests = Requests::default();
    let (http, server) = serve_app(app, requests.clone()).await;
    assert!(
        apply::run(&http, &plan, options(temp.path(), ApplyMode::Records))
            .await
            .is_err()
    );
    assert!(requests.lock().unwrap().is_empty());

    db::insert_node("app-prod", "app-prod", &[], Utc::now())
        .await
        .unwrap();
    let plan = Plan::open(&write_plan(temp.path(), &[shape_plan(&shape)])).unwrap();
    apply::run(&http, &plan, options(temp.path(), ApplyMode::Records))
        .await
        .unwrap();
    let clone = prepare_clone(&shape).await;
    let env = temp.path().join(".env");
    let settings = plan.projects[0].production.as_ref().unwrap();
    for contents in [
        format!("SECRET={APP_SECRET}\n"),
        format!("APP_KEY={APP_KEY}\nAPP_KEY=base64:other\n"),
        format!("APP_KEY={APP_KEY}\nSECRET=\"${{MISSING_SECRET}}\"\n"),
    ] {
        std::fs::write(&env, contents).unwrap();
        let error = settings
            .import_environment(&shape.slug, &env)
            .await
            .unwrap_err()
            .to_string();
        assert!(!error.contains(APP_KEY) && !error.contains(APP_SECRET));
        assert_eq!(
            idb::environment(clone.id).await.unwrap()["APP_KEY"],
            CLONE_KEY
        );
    }
    db::sql("UPDATE instances SET release_live = ?2 WHERE id = ?1")
        .unwrap()
        .bind(clone.id)
        .bind(super::COMMIT)
        .statement()
        .await
        .unwrap();
    std::fs::write(&env, format!("APP_KEY={APP_KEY}\n")).unwrap();
    assert!(
        settings
            .import_environment(&shape.slug, &env)
            .await
            .unwrap_err()
            .to_string()
            .contains("first release")
    );
    requests.lock().unwrap().clear();
    assert!(
        apply::run(&http, &plan, options(temp.path(), ApplyMode::Real))
            .await
            .is_err()
    );
    assert!(
        requests
            .lock()
            .unwrap()
            .iter()
            .all(|(method, _)| *method == Method::GET)
    );
    assert_eq!(
        idb::environment(clone.id).await.unwrap()["APP_KEY"],
        CLONE_KEY
    );
    server.abort();
}
