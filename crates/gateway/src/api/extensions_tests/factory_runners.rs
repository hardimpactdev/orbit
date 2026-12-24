use orbit_gateway_test_support::github::{TEST_KEY, store_app};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, header::AUTHORIZATION},
    routing::{delete, get, post},
};
use chrono::{TimeDelta, Utc};
use orbit_extension::{Host, OperationFacts, OperationStatus, ci_places::CiPlaces};
use orbit_proto::{action, rpc};
use uuid::Uuid;

use super::*;
use crate::{
    api::tests::{assert_operations_hold_none_of, record_serving},
    bus, db,
};

const PATH: &str = "/api/v1/ci/runners";
const CONFIGURE: &str = "/api/v1/ci/runners/build";
const NODE: &str = "build";
const TOOL: &str = "ci-runners";
const APP_TOKEN: &str = "ghs_fixture_runner_admin";
const REGISTRATION: &str = "fixture-ephemeral-runner-registration";

#[derive(Default)]
struct Fixture {
    mints: usize,
    registered: Option<String>,
    busy: bool,
    state: Option<&'static str>,
    /// The repository is deleted or the App uninstalled: GitHub answers 404.
    gone: bool,
    /// The node refuses to start the runner container.
    start_fails: bool,
}

type Shared = Arc<Mutex<Fixture>>;

fn app(fixture: &Shared) -> Application {
    let github = Router::new()
        .route("/repos/acme/probe-project/installation", get(installation))
        .route(
            "/app/installations/5/access_tokens",
            post(installation_token),
        )
        .route("/repos/acme/probe-project", get(repository))
        .route(
            "/repos/acme/probe-project/actions/runners/registration-token",
            post(registration),
        )
        .route("/repos/acme/probe-project/actions/runners", get(runners))
        .route(
            "/repos/acme/probe-project/actions/runners/{runner}",
            delete(remove),
        )
        .with_state(Arc::clone(fixture));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    tokio::spawn(async move { axum::serve(listener, github).await.unwrap() });

    let fixture = Arc::clone(fixture);
    crate::app::testing_mcp_from(crate::app::testing_builder(move |state| {
        state.github_api = api.clone().into();
        let fixture = Arc::clone(&fixture);
        state.bus = Arc::new(
            bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(
                bus::fake::Agent::new(move |kind, params| {
                    let mut fixture = fixture.lock().unwrap();
                    Ok(match kind {
                        action::PROCESS_CREATE => {
                            assert_eq!(params["runtime"], "docker");
                            assert_eq!(
                                params["environment"]["ACTIONS_RUNNER_INPUT_TOKEN"],
                                REGISTRATION
                            );
                            assert_eq!(params["mounts"], json!([]));
                            assert!(
                                !params["startup"]["command"]
                                    .to_string()
                                    .contains(REGISTRATION)
                            );
                            fixture.registered = Some(params["name"].as_str().unwrap().into());
                            fixture.state = Some("running");
                            json!({"state": "running"})
                        }
                        action::PROCESS_STOP => {
                            assert!(!fixture.busy);
                            fixture.state = Some("exited");
                            json!({"state": "exited"})
                        }
                        action::PROCESS_START => {
                            assert_eq!(fixture.state, Some("exited"));
                            if fixture.start_fails {
                                return Err(orbit_proto::ActionError::coded(
                                    "docker.start_failed",
                                    "the container did not start",
                                ));
                            }
                            fixture.state = Some("running");
                            json!({"state": "running"})
                        }
                        action::PROCESS_DESTROY => {
                            assert!(!fixture.busy);
                            fixture.state = None;
                            json!({"removed": true})
                        }
                        rpc::kind::DOCKER_PROCESS_STATE => json!(fixture.state),
                        rpc::kind::PROCESS_LOGS => {
                            json!({"unit": "runner", "output": REGISTRATION})
                        }
                        _ => panic!("unexpected action {kind}"),
                    })
                }),
            ),
        );
    }))
}

async fn installation(
    State(fixture): State<Shared>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    assert_app_jwt(&headers);
    if fixture.lock().unwrap().gone {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(Json(
        json!({"id": 5, "permissions": {"administration": "write"}}),
    ))
}

async fn installation_token(headers: HeaderMap, Json(body): Json<Value>) -> Json<Value> {
    assert_app_jwt(&headers);
    assert_eq!(
        body,
        json!({"repositories": ["probe-project"], "permissions": {"administration": "write"}})
    );
    Json(json!({
        "token": APP_TOKEN,
        "permissions": {"administration": "write", "metadata": "read"},
        "expires_at": (Utc::now() + TimeDelta::minutes(55)).to_rfc3339()
    }))
}

fn assert_app_jwt(headers: &HeaderMap) {
    assert!(
        headers[AUTHORIZATION]
            .to_str()
            .unwrap()
            .starts_with("Bearer ey")
    );
}

fn assert_installation_token(headers: &HeaderMap) {
    assert_eq!(headers[AUTHORIZATION], format!("Bearer {APP_TOKEN}"));
}

async fn repository(headers: HeaderMap) -> Json<Value> {
    assert_installation_token(&headers);
    Json(json!({"private": true}))
}

async fn registration(State(fixture): State<Shared>, headers: HeaderMap) -> Json<Value> {
    assert_installation_token(&headers);
    fixture.lock().unwrap().mints += 1;
    Json(json!({
        "token": REGISTRATION,
        "expires_at": (Utc::now() + TimeDelta::minutes(59)).to_rfc3339()
    }))
}

async fn runners(
    State(fixture): State<Shared>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    assert_installation_token(&headers);
    let fixture = fixture.lock().unwrap();
    if fixture.gone {
        return Err(StatusCode::NOT_FOUND);
    }
    let runners: Vec<_> = fixture
        .registered
        .iter()
        .filter(|name| **name == query["name"])
        .map(|name| json!({"id": 45, "name": name, "busy": fixture.busy}))
        .collect();
    Ok(Json(
        json!({"total_count": runners.len(), "runners": runners}),
    ))
}

async fn remove(
    State(fixture): State<Shared>,
    Path(id): Path<u64>,
    headers: HeaderMap,
) -> StatusCode {
    assert_installation_token(&headers);
    assert_eq!(id, 45);
    let mut fixture = fixture.lock().unwrap();
    assert!(fixture.state.is_none());
    assert!(fixture.registered.take().is_some());
    StatusCode::NO_CONTENT
}

async fn configure(s: &TestState, host: &dyn Host, projects: Value) -> OperationFacts {
    let (status, body) = call(
        s,
        Method::PUT,
        CONFIGURE,
        Some(json!({"projects": projects})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert!(!body.to_string().contains(REGISTRATION));
    let id = serde_json::from_value(body["data"]["id"].clone()).unwrap();
    host.wait_operation(id, Duration::from_secs(5))
        .await
        .unwrap()
}

/// Like [`configure`], but tolerates a brief `409 extension.busy` while a background `schedule_reconcile()`
/// triggered by a failed-restart `pool.release` finishes holding the node lock. Any other refusal (such as
/// `ci.place_held`) still fails immediately.
async fn configure_after_reconcile(
    s: &TestState,
    host: &dyn Host,
    projects: Value,
) -> OperationFacts {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let (status, body) = call(
            s,
            Method::PUT,
            CONFIGURE,
            Some(json!({"projects": projects})),
        )
        .await;
        if status == StatusCode::CONFLICT
            && code(&body) == "extension.busy"
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        }
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert!(!body.to_string().contains(REGISTRATION));
        let id = serde_json::from_value(body["data"]["id"].clone()).unwrap();
        return host
            .wait_operation(id, Duration::from_secs(5))
            .await
            .unwrap();
    }
}

async fn listing(s: &TestState) -> Value {
    let (status, body) = call(s, Method::GET, PATH, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.to_string().contains(REGISTRATION));
    body
}

#[tokio::test]
async fn factory_runners_register_reconcile_share_places_and_teardown() {
    let fixture = Shared::default();
    let app = app(&fixture);
    app.scope(async || {
        let s = state(&app).await;
        assert!(!tool_names(&s).await.contains(&TOOL.to_owned()));
        let (status, body) = call(&s, Method::GET, PATH, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(code(&body), "extension.disabled");
        let (body, is_error) = tool(&s, TOOL, json!({})).await;
        assert!(is_error);
        assert_eq!(code(&body), "extension.disabled");

        let project = create_project(&s).await;
        record_serving().await;
        store_app(TEST_KEY).await;
        enable_tasks(&s).await;
        assert!(tool_names(&s).await.contains(&TOOL.to_owned()));
        let now = Utc::now();
        db::insert_node(NODE, "10.44.0.42", &[], now).await.unwrap();
        let agent = s.bus.agent().unwrap();
        db::record_seal_key(NODE, &agent.seal_key(NODE))
            .await
            .unwrap();
        assert!(
            crate::presence::test_seen(NODE, "0.1.0", now)
                .await
                .unwrap()
        );

        let host = app.resolve::<dyn Host>().await;
        let pool = app.resolve::<dyn CiPlaces>().await;
        let desired = json!([project, null]);
        let result = configure(&s, &*host, desired.clone()).await;
        assert_eq!(result.status, OperationStatus::Succeeded, "{result:?}");
        let http = listing(&s).await;
        let (mcp, is_error) = tool(&s, TOOL, json!({})).await;
        assert!(!is_error);
        assert_eq!(http, mcp);
        let runner = &http["data"][0]["runner"];
        assert_eq!(runner["project_id"], project);
        assert_eq!(runner["runtime_status"], "running");
        assert!(http["data"][1]["runner"].is_null());
        let process_id = runner["process_id"].as_i64().unwrap();
        let (status, logs) = call(
            &s,
            Method::GET,
            &format!("/api/v1/processes/{process_id}/logs"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{logs}");
        assert!(!logs.to_string().contains(REGISTRATION));
        assert!(
            agent
                .wire_orders()
                .iter()
                .all(|order| !format!("{:?}", order.order).contains(REGISTRATION))
        );

        let proof_only = Uuid::new_v4();
        let runner_place = Uuid::new_v4();
        fixture.lock().unwrap().busy = true;
        assert_eq!(pool.claim(&*host, NODE, proof_only).await.unwrap(), Some(2));
        assert_eq!(pool.claim(&*host, NODE, runner_place).await.unwrap(), None);
        assert_eq!(
            listing(&s).await["data"][0]["runner"]["runtime_status"],
            "running"
        );
        fixture.lock().unwrap().busy = false;
        assert_eq!(
            pool.claim(&*host, NODE, runner_place).await.unwrap(),
            Some(1)
        );
        assert_eq!(
            pool.claim(&*host, NODE, runner_place).await.unwrap(),
            Some(1)
        );
        let current = listing(&s).await;
        assert_eq!(current["data"][0]["runner"]["runtime_status"], "exited");
        assert_eq!(current["data"][0]["proof_copy"], runner_place.to_string());
        assert_eq!(
            configure(&s, &*host, json!([])).await.status,
            OperationStatus::Failed
        );
        pool.release(&*host, NODE, proof_only).await.unwrap();
        pool.release(&*host, NODE, runner_place).await.unwrap();
        assert_eq!(
            listing(&s).await["data"][0]["runner"]["runtime_status"],
            "running"
        );
        assert_eq!(
            fixture.lock().unwrap().mints,
            1,
            "resume reuses its registration"
        );

        fixture.lock().unwrap().state = None;
        assert_eq!(
            listing(&s).await["data"][0]["runner"]["runtime_status"],
            "absent"
        );
        assert_eq!(
            configure(&s, &*host, desired).await.status,
            OperationStatus::Succeeded
        );
        assert_eq!(
            fixture.lock().unwrap().mints,
            2,
            "recreation mints a fresh token"
        );
        assert_eq!(
            listing(&s).await["data"][0]["runner"]["runtime_status"],
            "running"
        );

        assert_eq!(
            configure(&s, &*host, json!([])).await.status,
            OperationStatus::Succeeded
        );
        assert_eq!(listing(&s).await, json!({"data": []}));
        {
            let fixture = fixture.lock().unwrap();
            assert!(fixture.registered.is_none());
            assert!(fixture.state.is_none());
        }
        assert!(
            db::processes::list_all(Some(NODE), None, 2)
                .await
                .unwrap()
                .is_empty()
        );
        assert_operations_hold_none_of(&[APP_TOKEN, REGISTRATION]).await;
        let activities = db::activities::list(&db::activities::Filter::default(), 100)
            .await
            .unwrap();
        assert!(!activities.is_empty());
        let activities = serde_json::to_string(&activities).unwrap();
        assert!(!activities.contains(APP_TOKEN));
        assert!(!activities.contains(REGISTRATION));
    })
    .await;
}

async fn runner_fixture(s: &TestState, app: &Application) -> (Arc<dyn Host>, i64) {
    let project = create_project(s).await;
    record_serving().await;
    store_app(TEST_KEY).await;
    enable_tasks(s).await;
    let now = Utc::now();
    db::insert_node(NODE, "10.44.0.42", &[], now).await.unwrap();
    let agent = s.bus.agent().unwrap();
    db::record_seal_key(NODE, &agent.seal_key(NODE))
        .await
        .unwrap();
    assert!(
        crate::presence::test_seen(NODE, "0.1.0", now)
            .await
            .unwrap()
    );
    let host = app.resolve::<dyn Host>().await;
    let result = configure(s, &*host, json!([project])).await;
    assert_eq!(result.status, OperationStatus::Succeeded, "{result:?}");
    (host.into(), project)
}

#[tokio::test]
async fn factory_runner_release_frees_the_place_when_the_restart_fails() {
    let fixture = Shared::default();
    let app = app(&fixture);
    app.scope(async || {
        let s = state(&app).await;
        let (host, _) = runner_fixture(&s, &app).await;
        let pool = app.resolve::<dyn CiPlaces>().await;
        let copy = Uuid::new_v4();
        assert_eq!(pool.claim(&*host, NODE, copy).await.unwrap(), Some(1));
        assert_eq!(listing(&s).await["data"][0]["proof_copy"], copy.to_string());

        fixture.lock().unwrap().start_fails = true;
        pool.release(&*host, NODE, copy).await.unwrap();
        let current = listing(&s).await;
        assert!(current["data"][0]["proof_copy"].is_null(), "{current}");
        assert_eq!(current["data"][0]["runner"]["runtime_status"], "exited");

        // The freed place takes a new claim and no longer blocks a configuration change.
        let next = Uuid::new_v4();
        assert_eq!(pool.claim(&*host, NODE, next).await.unwrap(), Some(1));
        pool.release(&*host, NODE, next).await.unwrap();
        assert_eq!(
            configure_after_reconcile(&s, &*host, json!([]))
                .await
                .status,
            OperationStatus::Succeeded
        );
        assert_eq!(listing(&s).await, json!({"data": []}));
    })
    .await;
}

#[tokio::test]
async fn factory_runner_teardown_proceeds_when_the_repository_is_gone() {
    let fixture = Shared::default();
    let app = app(&fixture);
    app.scope(async || {
        let s = state(&app).await;
        let (host, _) = runner_fixture(&s, &app).await;
        fixture.lock().unwrap().gone = true;

        // The assigned runner holds the Project, and the refusal leaves its settings as they were.
        let (status, body) = patch_project(&s, json!({"maintenance": "on"})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = call(&s, Method::DELETE, PROJECT, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(code(&body), "ci.project_has_runners");
        let (_, kept) = call(&s, Method::GET, PROJECT, None).await;
        assert_eq!(kept["data"]["maintenance"], "on", "{kept}");

        assert_eq!(
            configure(&s, &*host, json!([])).await.status,
            OperationStatus::Succeeded
        );
        // No row is left, so `ci.project_has_runners` no longer blocks deleting the Project.
        assert_eq!(listing(&s).await, json!({"data": []}));
        let (status, body) = call(&s, Method::DELETE, PROJECT, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(fixture.lock().unwrap().state.is_none());
        assert!(
            db::processes::list_all(Some(NODE), None, 2)
                .await
                .unwrap()
                .is_empty()
        );
    })
    .await;
}
