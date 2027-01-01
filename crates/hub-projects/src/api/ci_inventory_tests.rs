//! `ci:inventory` against a fake GitHub and seeded SQLite records.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, TimeDelta, Utc};
use laravel::Application;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::api::tests::{HubRequests, TestState, state};
use crate::db::{self, actions as adb, scaleset as sdb, scaleset_macos as mdb};
use crate::github::{
    Credentials,
    inventory::{self, ReadStatus, Target},
    tests::TEST_KEY,
    token::cache_tests::store_app,
};

const ORBIT: i64 = 1_486_801_149;
const UNNAMED: i64 = 42;
const REPO_INSTALLATION: i64 = 20;
const SESSION: &str = "synthetic-scaleset-session-5e1d";
const ORDER: &str = "synthetic-scaleset-order-8a2c";
const TOKEN_PREFIX: &str = "ghs_inventory_secret_";
/// What follows the Operation ID in a `ci.scaleset_run` order ID (`<operation>.<kind>.<step>`).
const ORDER_SUFFIX: &str = ".ci-scaleset-run.run";

/// What the fake GitHub received: method and path with query, and the JSON body of a token request.
type Log = Arc<Mutex<Vec<(String, Value)>>>;

static SERVERS: LazyLock<Mutex<HashMap<String, Log>>> = LazyLock::new(Mutex::default);

fn start_github() -> String {
    let log = Log::default();
    let routes = Router::new()
        .route("/app/installations/{id}/access_tokens", post(mint))
        .route("/orgs/{org}/actions/runners", get(org_runners))
        .route("/repos/{owner}/{name}/actions/runners", get(repo_runners))
        .with_state(Arc::clone(&log));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    SERVERS.lock().unwrap().insert(api.clone(), log);
    api
}

fn received(api: &str) -> Vec<(String, Value)> {
    SERVERS.lock().unwrap()[api].lock().unwrap().clone()
}

fn with_github() -> Application {
    crate::app::testing_with(|state| state.github_api = start_github().into())
}

fn bearer(headers: &HeaderMap) -> &str {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default()
}

async fn mint(
    State(log): State<Log>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !bearer(&headers).starts_with("ey") {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let count = {
        let mut log = log.lock().unwrap();
        log.push((
            format!("POST /app/installations/{id}/access_tokens"),
            body.clone(),
        ));
        log.len()
    };
    let mut permissions = body["permissions"].clone();
    permissions["metadata"] = json!("read");
    match id {
        12 => return StatusCode::UNPROCESSABLE_ENTITY.into_response(),
        17 => permissions["organization_self_hosted_runners"] = json!("write"),
        _ => {}
    }
    let mut reply = json!({
        "token": format!("{TOKEN_PREFIX}{count}"),
        "expires_at": (Utc::now() + TimeDelta::minutes(59)).to_rfc3339(),
        "permissions": permissions,
    });
    if let Some(ids) = body["repository_ids"].as_array() {
        reply["repositories"] = ids.iter().map(|id| json!({"id": id})).collect();
        reply["repository_selection"] = json!("selected");
    }
    Json(reply).into_response()
}

fn runner(id: i64) -> Value {
    json!({
        "id": id, "name": format!("ci-sabre-{id}"), "os": "linux", "status": "online", "busy": id % 2 == 0,
        "ephemeral": false, "runner_group_id": 1,
        "labels": [{"id": 1, "name": "self-hosted", "type": "read-only"}, {"id": 2, "name": "orbit-linux", "type": "custom"}],
    })
}

fn listed(
    log: &Log,
    path: String,
    query: &HashMap<String, String>,
    headers: &HeaderMap,
) -> Option<Response> {
    log.lock().unwrap().push((
        format!(
            "GET {path}?per_page={}&page={}",
            query.get("per_page").map_or("", String::as_str),
            query.get("page").map_or("", String::as_str),
        ),
        Value::Null,
    ));
    (!bearer(headers).starts_with(TOKEN_PREFIX)).then(|| StatusCode::UNAUTHORIZED.into_response())
}

async fn org_runners(
    State(log): State<Log>,
    Path(org): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Some(refused) = listed(
        &log,
        format!("/orgs/{org}/actions/runners"),
        &query,
        &headers,
    ) {
        return refused;
    }
    if org.starts_with("acme-stalled") {
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
    match org.as_str() {
        "acme-slow" => {
            tokio::time::sleep(Duration::from_millis(800)).await;
            Json(json!({"total_count": 1, "runners": [runner(5)]})).into_response()
        }
        "acme-ok" => {
            let runners: Vec<Value> = if query.get("page").map(String::as_str) == Some("1") {
                (1..=100).map(runner).collect()
            } else {
                vec![json!({
                    "id": 101, "name": "ci-ephemeral", "os": "macOS", "status": "offline", "busy": false,
                    "labels": [{"name": "orbit-macos"}],
                })]
            };
            Json(json!({"total_count": 101, "runners": runners})).into_response()
        }
        "acme-limited" => StatusCode::TOO_MANY_REQUESTS.into_response(),
        "acme-spent" => (
            StatusCode::FORBIDDEN,
            [
                ("x-ratelimit-remaining", "0"),
                ("x-ratelimit-reset", "4102444800"),
            ],
        )
            .into_response(),
        "acme-forbidden" => (
            StatusCode::FORBIDDEN,
            Json(json!({"message": "Resource not accessible by integration"})),
        )
            .into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn repo_runners(
    State(log): State<Log>,
    Path((owner, name)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let path = format!("/repos/{owner}/{name}/actions/runners");
    if let Some(refused) = listed(&log, path, &query, &headers) {
        return refused;
    }
    Json(json!({"total_count": 1, "runners": [runner(7)]})).into_response()
}

fn installation(
    id: i64,
    account: &str,
    organization: bool,
    suspended: bool,
) -> db::github::Installation {
    db::github::Installation {
        id,
        account: account.into(),
        account_type: if organization {
            db::github::OwnerType::Organization
        } else {
            db::github::OwnerType::User
        },
        repositories: db::github::RepositorySelection::All,
        suspended,
    }
}

async fn store_installations() {
    let installations = [
        installation(11, "acme-ok", true, false),
        installation(12, "acme-denied", true, false),
        installation(13, "acme-suspended", true, true),
        installation(14, "acme-limited", true, false),
        installation(15, "acme-spent", true, false),
        installation(16, "acme-forbidden", true, false),
        installation(17, "acme-wide", true, false),
        installation(18, "someone", false, false),
    ];
    assert!(
        db::github::observe(77, &installations, Utc::now())
            .await
            .unwrap()
    );
}

async fn operation(kind: &str, params: Value) -> Uuid {
    for node in ["sabre", "nick"] {
        orbit_hub_core::testing::ensure_node(node).await;
    }
    orbit_hub_core::operations::record("sabre", kind, params)
        .await
        .unwrap()
        .id
}

async fn proof(name: &str, now: DateTime<Utc>) -> Uuid {
    let id = operation(
        crate::api::scaleset::KIND,
        json!({"job_name": format!("{name}-job"), "scale_set_name": name}),
    )
    .await;
    sdb::insert(
        &sdb::NewProofRecord {
            operation_id: id,
            run_id: name,
            node: "sabre",
            organization: "hardimpactdev",
            installation_id: 164_772_419,
            repository: "hardimpactdev/orbit",
            repository_id: ORBIT,
            scale_set_name: name,
            runner_group_id: 1,
            owner_name: name,
            image_alias: "orbit-ci",
            image_fingerprint: "f".repeat(64).as_str(),
        },
        now,
    )
    .await
    .unwrap();
    id
}

async fn macos_set(name: &str, now: DateTime<Utc>) -> Uuid {
    let id = Uuid::new_v4();
    mdb::insert_set(
        &mdb::NewSetRecord {
            id,
            node: "nick",
            organization: "hardimpactdev",
            organization_id: 1,
            installation_id: 164_772_419,
            repository: "hardimpactdev/orbit-mac",
            repository_id: 77_000,
            scale_set_name: name,
            runner_group_id: 1,
            owner_name: name,
        },
        now,
    )
    .await
    .unwrap();
    id
}

async fn macos_assignment(
    name: &str,
    job_id: i64,
    host_slot: Option<u8>,
    now: DateTime<Utc>,
) -> Uuid {
    let id = operation(crate::api::scaleset::MACOS_NATIVE_KIND, json!({})).await;
    mdb::insert_assignment(
        &mdb::NewAssignmentRecord {
            operation_id: id,
            run_id: name,
            node: "nick",
            host_slot,
            organization: "hardimpactdev",
            organization_id: 1,
            installation_id: 164_772_419,
            repository: "hardimpactdev/orbit-mac",
            repository_id: 77_000,
            scale_set_name: name,
            runner_group_id: 1,
            workflow_path: ".github/workflows/mac.yml",
            git_ref: "refs/heads/main",
            head_sha: &"a".repeat(40),
            workflow_run_id: 5,
            run_attempt: 1,
            job_name: name,
            job_id,
        },
        now,
    )
    .await
    .unwrap();
    id
}

fn attempt(run_id: i64, status: adb::Status, now: DateTime<Utc>) -> adb::Attempt {
    adb::Attempt {
        repository_id: ORBIT,
        run_id,
        run_attempt: 1,
        workflow: "CI".into(),
        head_sha: "0123456789abcdef0123456789abcdef01234567".into(),
        event: "pull_request".into(),
        pull_request: Some(330),
        status,
        completed_at: (status == adb::Status::Completed).then_some(now),
        read_at: now,
    }
}

/// A job created at `created_at`; completed at `completed_at` when given, otherwise still running.
fn job(
    job_id: i64,
    created_at: DateTime<Utc>,
    completed_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> adb::Job {
    let done = completed_at.is_some();
    adb::Job {
        job_id,
        name: Some(format!("job {job_id}")),
        labels: vec!["orbit-linux".into()],
        status: if done {
            adb::Status::Completed
        } else {
            adb::Status::InProgress
        },
        created_at,
        started_at: Some(created_at),
        completed_at,
        runner_id: Some(7),
        runner_name: Some("ci-sabre-7".into()),
        conclusion: done.then(|| "success".into()),
        read_at: now,
    }
}

/// Scale Set records in every phase class and Actions jobs inside and outside the window.
async fn seed_sqlite() {
    let now = Utc::now();
    let cleaned = proof("orbit-ci-cleaned", now - TimeDelta::hours(2)).await;
    sdb::mark_cleaned(cleaned, now - TimeDelta::hours(2))
        .await
        .unwrap();
    let quarantined = proof("orbit-ci-quarantined", now - TimeDelta::hours(1)).await;
    sdb::mark_quarantined(
        quarantined,
        true,
        false,
        "Orbit Agent cleanup unverified",
        now,
    )
    .await
    .unwrap();

    macos_set("orbit-mac-active", now).await;
    let cleaned_set = macos_set("orbit-mac-cleaned", now - TimeDelta::hours(3)).await;
    mdb::mark_set_cleaned(cleaned_set, now - TimeDelta::hours(3))
        .await
        .unwrap();
    let busy = macos_assignment("orbit-mac-busy", 900, Some(1), now).await;
    // The reason `macos.rs` stores when the Orbit Agent is offline, naming the order it could not verify.
    mdb::mark_assignment_quarantined(
        busy,
        true,
        false,
        &format!(
            "Orbit Agent node nick is offline; cannot verify cleanup for order {busy}{ORDER_SUFFIX}"
        ),
        now,
    )
    .await
    .unwrap();
    let done = macos_assignment("orbit-mac-done", 901, None, now - TimeDelta::hours(3)).await;
    mdb::mark_assignment_cleaned(done, now - TimeDelta::hours(3))
        .await
        .unwrap();

    // Secret-adjacent columns the inventory must never read.
    for statement in [
        "UPDATE ci_scaleset_proofs SET session_id = ?1, order_id = ?2",
        "UPDATE ci_scaleset_macos_sets SET session_id = ?1 WHERE ?2 IS NOT NULL",
        "UPDATE ci_scaleset_macos_assignments SET order_id = ?2, queue_job_id = ?1",
    ] {
        db::sql(statement)
            .unwrap()
            .bind(SESSION)
            .bind(ORDER)
            .statement()
            .await
            .unwrap();
    }

    adb::add_source(ORBIT, REPO_INSTALLATION, now)
        .await
        .unwrap();
    adb::add_source(UNNAMED, REPO_INSTALLATION, now)
        .await
        .unwrap();
    let old = now - TimeDelta::days(3);
    let observed = [
        // An old attempt still running: its active job stays however old; a job completed 25 hours ago does not,
        // and one created 25 hours ago but completed an hour ago does.
        adb::Observed {
            attempt: attempt(1, adb::Status::InProgress, now),
            jobs: vec![
                job(10, old, None, now),
                job(11, old, Some(now - TimeDelta::hours(25)), now),
                job(
                    12,
                    now - TimeDelta::hours(25),
                    Some(now - TimeDelta::hours(1)),
                    now,
                ),
            ],
        },
        // A recent completed attempt stays.
        adb::Observed {
            attempt: attempt(2, adb::Status::Completed, now),
            jobs: vec![job(
                20,
                now - TimeDelta::hours(1),
                Some(now - TimeDelta::minutes(30)),
                now,
            )],
        },
    ];
    adb::record(ORBIT, &observed, &adb::Progress::default(), now)
        .await
        .unwrap();
}

fn assert_no_secret(text: &str) {
    for secret in [
        TOKEN_PREFIX,
        SESSION,
        ORDER,
        ORDER_SUFFIX,
        "eyJ",
        "BEGIN RSA",
        "session_id",
        "order_id",
    ] {
        assert!(!text.contains(secret), "the answer holds {secret}: {text}");
    }
}

async fn inventory(s: &TestState) -> Value {
    let res = s.app.request(Method::GET, "/api/v1/ci/inventory").await;
    assert_eq!(res.status(), StatusCode::OK, "{}", res.text());
    assert_eq!(res.header("cache-control"), Some("no-store"));
    let text = res.text();
    assert_no_secret(&text);
    serde_json::from_str(&text).unwrap()
}

fn assert_sqlite_parts(data: &Value) {
    let proofs = data["scalesets"]["linux_proofs"].as_array().unwrap();
    assert_eq!(proofs.len(), 1, "{proofs:?}");
    assert_eq!(proofs[0]["scale_set_name"], "orbit-ci-quarantined");
    assert_eq!(proofs[0]["job_name"], "orbit-ci-quarantined-job");
    assert_eq!(proofs[0]["phase"], "quarantined");
    assert_eq!(proofs[0]["repository"], "hardimpactdev/orbit");
    assert_eq!(
        proofs[0]["quarantine_reason"],
        "Orbit Agent cleanup unverified"
    );

    let sets = data["scalesets"]["macos_sets"].as_array().unwrap();
    assert_eq!(sets.len(), 1, "{sets:?}");
    assert_eq!(sets[0]["scale_set_name"], "orbit-mac-active");
    assert_eq!(sets[0]["phase"], "creating_scale_set");
    assert_eq!(sets[0]["scale_set_id"], Value::Null);

    let assignments = data["scalesets"]["macos_assignments"].as_array().unwrap();
    assert_eq!(assignments.len(), 1, "{assignments:?}");
    assert_eq!(assignments[0]["job_name"], "orbit-mac-busy");
    assert_eq!(assignments[0]["job_id"], 900);
    assert_eq!(assignments[0]["host_slot"], 1);
    assert_eq!(assignments[0]["phase"], "quarantined");
    assert_eq!(
        assignments[0]["quarantine_reason"],
        "Orbit Agent node nick is offline; cannot verify cleanup for order [REDACTED]",
        "the order the reason named is not answered"
    );

    let actions = &data["actions"];
    assert_eq!(actions["window_hours"], 24);
    let sources = actions["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 2);
    assert_eq!(sources[0]["repository_id"], UNNAMED);
    assert_eq!(sources[0]["repository"], Value::Null);
    assert_eq!(sources[1]["repository"], "hardimpactdev/orbit");
    assert_eq!(sources[1]["state"], "current");
    assert_eq!(sources[1]["active_attempts"], 1);
    let jobs: Vec<_> = actions["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|j| j["job_id"].as_i64().unwrap())
        .collect();
    assert_eq!(
        jobs,
        vec![10, 20, 12],
        "active first, then latest completion; a job completed 25 hours ago is left out"
    );
    let recent = &actions["jobs"][1];
    assert_eq!(recent["repository"], "hardimpactdev/orbit");
    assert_eq!(recent["workflow"], "CI");
    assert_eq!(recent["pull_request"], 330);
    assert_eq!(recent["labels"], json!(["orbit-linux"]));
    assert_eq!(recent["status"], "completed");
    assert_eq!(recent["conclusion"], "success");
    assert_eq!(recent["runner_name"], "ci-sabre-7");
}

#[laravel::test(app = with_github)]
async fn without_a_github_app_the_inventory_answers_sqlite_only(app: Application) {
    let s = state(&app).await;
    seed_sqlite().await;
    let body = inventory(&s).await;
    let data = &body["data"];
    assert_eq!(data["github_app_configured"], false);
    assert_eq!(data["organizations"], json!([]));
    assert_eq!(data["repositories"], json!([]));
    assert!(data["generated_at"].is_string());
    assert_sqlite_parts(data);
    assert!(
        received(&s.github_api).is_empty(),
        "no GitHub call without an App"
    );
}

#[laravel::test(app = with_github)]
async fn organizations_and_repositories_list_runners_with_isolated_failures(app: Application) {
    let s = state(&app).await;
    store_app(TEST_KEY).await;
    store_installations().await;
    seed_sqlite().await;

    let body = inventory(&s).await;
    let data = &body["data"];
    assert_eq!(data["github_app_configured"], true);
    assert_sqlite_parts(data);

    let organizations = data["organizations"].as_array().unwrap();
    let by_account: HashMap<&str, &Value> = organizations
        .iter()
        .map(|o| (o["account"].as_str().unwrap(), o))
        .collect();
    assert_eq!(organizations.len(), 7, "user installations are left out");
    assert!(!by_account.contains_key("someone"));
    let status = |account: &str| {
        let org = by_account[account];
        (org["status"].as_str().unwrap(), org["error_code"].clone())
    };
    assert_eq!(status("acme-ok"), ("ok", Value::Null));
    assert_eq!(
        status("acme-denied"),
        ("forbidden", json!("github.permission_missing"))
    );
    assert_eq!(status("acme-suspended"), ("suspended", Value::Null));
    assert_eq!(
        status("acme-limited"),
        ("rate_limited", json!("github.rate_limited"))
    );
    assert_eq!(
        status("acme-spent"),
        ("rate_limited", json!("github.rate_limited"))
    );
    assert_eq!(
        status("acme-forbidden"),
        ("forbidden", json!("github.permission_missing"))
    );
    assert_eq!(
        status("acme-wide"),
        ("unavailable", json!("github.unavailable"))
    );
    for (account, org) in &by_account {
        if *account != "acme-ok" {
            assert_eq!(org["runners"], json!([]), "{account}");
        }
    }

    let ok = by_account["acme-ok"];
    assert_eq!(ok["installation_id"], 11);
    let mut runners = ok["runners"].as_array().unwrap().clone();
    for runner in &mut runners {
        let since = runner.as_object_mut().unwrap().remove("since").unwrap();
        assert_eq!(since, ok["observed_at"], "first seen in this read");
    }
    assert_eq!(runners.len(), 101, "both pages are read");
    assert_eq!(
        runners[1],
        json!({"id": 2, "name": "ci-sabre-2", "os": "linux", "status": "online", "busy": true,
            "ephemeral": false, "runner_group_id": 1, "labels": ["self-hosted", "orbit-linux"], "node": null})
    );
    assert_eq!(
        runners[100],
        json!({"id": 101, "name": "ci-ephemeral", "os": "macOS", "status": "offline", "busy": false,
            "ephemeral": false, "runner_group_id": null, "labels": ["orbit-macos"], "node": null})
    );

    let repositories = data["repositories"].as_array().unwrap();
    assert_eq!(
        repositories.len(),
        1,
        "only sources with a known name are read"
    );
    assert_eq!(repositories[0]["repository"], "hardimpactdev/orbit");
    assert_eq!(repositories[0]["repository_id"], ORBIT);
    assert_eq!(repositories[0]["installation_id"], REPO_INSTALLATION);
    assert_eq!(repositories[0]["status"], "ok");
    assert_eq!(repositories[0]["error_code"], Value::Null);
    assert_eq!(repositories[0]["runners"][0]["name"], "ci-sabre-7");

    let calls = received(&s.github_api);
    let paths: Vec<&str> = calls.iter().map(|(path, _)| path.as_str()).collect();
    assert!(paths.contains(&"GET /orgs/acme-ok/actions/runners?per_page=100&page=1"));
    assert!(paths.contains(&"GET /orgs/acme-ok/actions/runners?per_page=100&page=2"));
    assert!(!paths.iter().any(|p| p.contains("page=3")));
    assert!(paths.contains(&"GET /repos/hardimpactdev/orbit/actions/runners?per_page=100&page=1"));
    assert!(
        !paths
            .iter()
            .any(|p| p.contains("/13/") || p.contains("acme-suspended") || p.contains("/18/")),
        "a suspended or user installation is never asked: {paths:?}"
    );
    assert!(
        !paths
            .iter()
            .any(|p| p.contains("acme-wide") || p.contains("acme-denied")),
        "no listing without an accepted token: {paths:?}"
    );
    for (path, body) in &calls {
        if !path.starts_with("POST") {
            continue;
        }
        assert!(!body.to_string().contains("write"), "{path}: {body}");
        if path == &format!("POST /app/installations/{REPO_INSTALLATION}/access_tokens") {
            assert_eq!(
                body,
                &json!({"repository_ids": [ORBIT], "permissions": {"administration": "read"}})
            );
        } else {
            assert_eq!(
                body,
                &json!({"permissions": {"organization_self_hosted_runners": "read"}})
            );
        }
    }

    // A second read within the cache's lifetime asks GitHub nothing.
    let again = inventory(&s).await;
    assert_eq!(again["data"]["organizations"], data["organizations"]);
    assert_eq!(
        received(&s.github_api).len(),
        calls.len(),
        "{:?}",
        &received(&s.github_api)[calls.len()..]
    );
}

/// What the Hub knew before stays: since when a runner is in its state, and when a listing was last good.
#[laravel::test(app = with_github)]
async fn a_runner_says_since_when_and_where_and_a_refusal_when_it_was_last_read(app: Application) {
    use db::ci_runners::{self, Listed, Seen};

    let s = state(&app).await;
    store_app(TEST_KEY).await;
    store_installations().await;
    seed_sqlite().await;
    let seen = |id: i64, status: &str| Seen {
        id,
        name: format!("before-{id}"),
        labels: vec![],
        status: status.into(),
    };
    let earlier = Utc::now() - TimeDelta::hours(5);
    let before = [seen(1, "online"), seen(2, "offline"), seen(500, "online")];
    for installation in [11, 14, 13] {
        ci_runners::record(Listed::Organization(installation), &before, true, earlier)
            .await
            .unwrap();
    }
    // The Scale Set registered this runner for its node.
    db::sql("UPDATE ci_scaleset_proofs SET runner_name = 'ci-sabre-7' WHERE phase = 'quarantined'")
        .unwrap()
        .statement()
        .await
        .unwrap();

    let body = inventory(&s).await;
    let organizations = body["data"]["organizations"].as_array().unwrap();
    let of = |account: &str| {
        let mut all = organizations.iter();
        all.find(|one| one["account"] == account).unwrap()
    };
    let ok = of("acme-ok");
    let runners = ok["runners"].as_array().unwrap();
    assert_eq!(runners[0]["name"], "ci-sabre-1", "renamed");
    assert_eq!(runners[0]["since"], json!(earlier));
    assert_eq!(runners[1]["since"], ok["observed_at"], "online again");
    assert_eq!(runners[100]["status"], "offline");
    let known = ci_runners::known().await.unwrap();
    let gone = known
        .iter()
        .find(|one| one.listed == Listed::Organization(11) && one.id == 500);
    assert!(!gone.unwrap().registered);

    // Refused or not asked: no runner is told, and none is offline or gone.
    for (account, status) in [
        ("acme-limited", "rate_limited"),
        ("acme-suspended", "suspended"),
    ] {
        let one = of(account);
        assert_eq!(one["status"], status);
        assert_eq!(one["observed_at"], json!(earlier), "{account}");
        assert_eq!(one["runners"], json!([]));
    }
    assert_eq!(of("acme-forbidden")["observed_at"], Value::Null);
    let kept = known
        .iter()
        .filter(|one| one.listed == Listed::Organization(14));
    assert!(
        kept.clone()
            .all(|one| one.registered && one.since == earlier)
    );
    assert_eq!(kept.count(), 3);

    let listed = &body["data"]["repositories"][0]["runners"][0];
    assert_eq!(listed["name"], "ci-sabre-7");
    assert_eq!(listed["node"], "sabre");
    assert_eq!(runners[6]["name"], "ci-sabre-7");
    assert_eq!(runners[6]["node"], Value::Null, "another organization's");
    let jobs = body["data"]["actions"]["jobs"].as_array().unwrap();
    assert!(jobs.iter().all(|job| job["name"].is_string()));
}

#[laravel::test(app = crate::app::testing)]
async fn the_cache_is_per_github_api(_app: Application) {
    let credentials = Credentials::new(77, TEST_KEY.into());
    let target = Target::Organization {
        installation_id: 11,
        account: "acme-ok".into(),
    };
    let (first, second) = (start_github(), start_github());
    for api in [&first, &second] {
        let read = inventory::runners(api, &credentials, &target).await;
        assert_eq!(read.status, ReadStatus::Ok);
        assert_eq!(read.runners.len(), 101);
        assert_eq!(received(api).len(), 3, "mint and two pages at {api}");
    }
    inventory::runners(&first, &credentials, &target).await;
    assert_eq!(received(&first).len(), 3, "a cached read asks nothing");
}

#[laravel::test(app = crate::app::testing)]
async fn a_cached_listing_expires_after_its_ttl(_app: Application) {
    let credentials = Credentials::new(77, TEST_KEY.into());
    let target = Target::Organization {
        installation_id: 14,
        account: "acme-limited".into(),
    };
    let api = start_github();
    let cache = inventory::Cache::default();
    let start = Instant::now();
    let read = cache.read(&api, &credentials, &target, start).await;
    assert_eq!(
        read.status,
        ReadStatus::RateLimited,
        "a refusal is kept too"
    );
    let just_before = start + inventory::TTL - Duration::from_millis(1);
    assert_eq!(
        cache.read(&api, &credentials, &target, just_before).await,
        read
    );
    assert_eq!(received(&api).len(), 2, "mint and the refused page");
    // Advance past GitHubApi's central rate-limit backoff so we specifically exercise inventory::Cache TTL expiry.
    orbit_github_api::GitHubApi::resolve_current()
        .await
        .clear_quotas();
    cache
        .read(&api, &credentials, &target, start + inventory::TTL)
        .await;
    assert_eq!(received(&api).len(), 4, "an expired listing is read again");
}

#[laravel::test(app = crate::app::testing)]
async fn concurrent_misses_for_one_target_share_one_read(_app: Application) {
    let credentials = Credentials::new(77, TEST_KEY.into());
    let target = Target::Organization {
        installation_id: 11,
        account: "acme-ok".into(),
    };
    let api = start_github();
    let cache = inventory::Cache::default();
    let now = Instant::now();
    let (a, b) = tokio::join!(
        cache.read(&api, &credentials, &target, now),
        cache.read(&api, &credentials, &target, now),
    );
    assert_eq!(a, b);
    assert_eq!(received(&api).len(), 3, "one mint and two pages");
}

#[laravel::test(app = crate::app::testing)]
async fn a_repository_token_must_cover_only_that_repository(_app: Application) {
    let credentials = Credentials::new(77, TEST_KEY.into());
    let api = start_github();
    // The fake grants the repository IDs it is asked for; a name that is not `owner/name` is never asked.
    let bad = Target::Repository {
        installation_id: REPO_INSTALLATION,
        repository_id: ORBIT,
        repository: "../orbit".into(),
    };
    let read = inventory::runners(&api, &credentials, &bad).await;
    assert_eq!(read.status, ReadStatus::Unavailable);
    assert!(received(&api).is_empty());
    let invalid_account = Target::Organization {
        installation_id: 11,
        account: "acme/../x".into(),
    };
    let read = inventory::runners(&api, &credentials, &invalid_account).await;
    assert_eq!(read.status, ReadStatus::Unavailable);
    assert!(received(&api).is_empty());
}

#[test]
fn quarantine_reasons_keep_prose_and_drop_identifiers() {
    use super::sanitize_reason;
    let op = "1d8998a2-e691-4fe1-9aa9-b55af651ac21";
    assert_eq!(
        sanitize_reason(&format!(
            "Orbit Agent node nick is offline; cannot verify cleanup for order {op}{ORDER_SUFFIX}"
        )),
        "Orbit Agent node nick is offline; cannot verify cleanup for order [REDACTED]"
    );
    assert_eq!(
        sanitize_reason(&format!("cleanup failed for order {op}.")),
        "cleanup failed for order [REDACTED]."
    );
    assert_eq!(
        sanitize_reason(
            "session 0123456789abcdef0123456789abcdef gone (eyJhbGciOi.eyJzdWIiOiIxIn0.c2lnbmF0dXJl)"
        ),
        "session [REDACTED] gone ([REDACTED])"
    );
    for kept in [
        "Orbit Agent cleanup unverified",
        "Scale Set orbit-ci-sabre-1 on node sabre timed out after 120s",
        "assignment orbit-mac-busy in phase WaitingCompletion lacks persisted order_id",
    ] {
        assert_eq!(sanitize_reason(kept), kept);
    }
    let long = "word ".repeat(200);
    assert_eq!(sanitize_reason(&long).chars().count(), 501);
}

#[laravel::test(app = with_github)]
async fn a_suspended_installation_s_repositories_are_not_read(app: Application) {
    let s = state(&app).await;
    store_app(TEST_KEY).await;
    let observe = |suspended: bool| async move {
        let installations = [installation(
            REPO_INSTALLATION,
            "hardimpactdev",
            true,
            suspended,
        )];
        db::github::observe(77, &installations, Utc::now())
            .await
            .unwrap();
    };
    observe(false).await;
    seed_sqlite().await;

    // Read once while active, so the repository's listing is cached.
    let body = inventory(&s).await;
    let repository = &body["data"]["repositories"][0];
    assert_eq!(repository["status"], "ok");
    assert!(repository["observed_at"].is_string());
    let asked = received(&s.github_api).len();
    assert!(asked > 0);

    observe(true).await;
    let body = inventory(&s).await;
    let data = &body["data"];
    assert_eq!(
        data["repositories"],
        json!([{
            "repository": "hardimpactdev/orbit", "repository_id": ORBIT, "installation_id": REPO_INSTALLATION,
            "status": "suspended", "error_code": null, "observed_at": repository["observed_at"], "runners": [],
        }]),
        "neither GitHub nor the cached listing is used"
    );
    assert_eq!(data["organizations"][0]["status"], "suspended");
    assert_eq!(received(&s.github_api).len(), asked, "GitHub is not asked");
    assert_sqlite_parts(data);
}

#[laravel::test(app = with_github)]
async fn stalled_listings_end_at_the_shared_deadline_with_the_rest_intact(app: Application) {
    let s = state(&app).await;
    store_app(TEST_KEY).await;
    let installations = [
        installation(11, "acme-ok", true, false),
        installation(41, "acme-stalled-1", true, false),
        installation(42, "acme-stalled-2", true, false),
    ];
    db::github::observe(77, &installations, Utc::now())
        .await
        .unwrap();
    seed_sqlite().await;

    let started = Instant::now();
    let body = inventory(&s).await;
    let took = started.elapsed();
    // Both stalled listings ran at once and ended together at the deadline, well inside the route's 30 seconds.
    assert!(took >= super::GITHUB_DEADLINE, "{took:?}");
    assert!(
        took < super::GITHUB_DEADLINE + Duration::from_secs(5),
        "{took:?}"
    );

    let data = &body["data"];
    let status = |i: usize| {
        let org = &data["organizations"][i];
        (
            org["account"].clone(),
            org["status"].clone(),
            org["error_code"].clone(),
        )
    };
    assert_eq!(status(0), (json!("acme-ok"), json!("ok"), Value::Null));
    for i in [1, 2] {
        assert_eq!(status(i).1, "unavailable");
        assert_eq!(status(i).2, "github.unavailable");
        assert_eq!(data["organizations"][i]["runners"], json!([]));
    }
    assert_eq!(
        data["organizations"][0]["runners"]
            .as_array()
            .unwrap()
            .len(),
        101
    );
    assert_eq!(data["repositories"][0]["status"], "ok");
    assert_sqlite_parts(data);
}

#[laravel::test(app = crate::app::testing)]
async fn runners_all_keeps_finished_listings_and_marks_the_rest_unavailable(_app: Application) {
    let credentials = Credentials::new(77, TEST_KEY.into());
    let api = start_github();
    let targets = [
        Target::Organization {
            installation_id: 11,
            account: "acme-ok".into(),
        },
        Target::Organization {
            installation_id: 41,
            account: "acme-stalled-1".into(),
        },
    ];
    let started = Instant::now();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let reads = inventory::runners_all(&api, &credentials, &targets, deadline).await;
    assert!(started.elapsed() < Duration::from_secs(4));
    assert_eq!(reads[0].status, ReadStatus::Ok);
    assert_eq!(reads[0].runners.len(), 101);
    assert_eq!(reads[1].status, ReadStatus::Unavailable);
    assert!(reads[1].runners.is_empty());
}

#[laravel::test(app = crate::app::testing)]
async fn a_dropped_read_caches_nothing(_app: Application) {
    let credentials = Credentials::new(77, TEST_KEY.into());
    let target = Target::Organization {
        installation_id: 43,
        account: "acme-slow".into(),
    };
    let api = start_github();
    let cache = inventory::Cache::default();
    let now = Instant::now();
    let cut = tokio::time::timeout(
        Duration::from_millis(200),
        cache.read(&api, &credentials, &target, now),
    )
    .await;
    assert!(cut.is_err(), "the read is still waiting on GitHub");
    let mints = |api: &str| {
        received(api)
            .iter()
            .filter(|(p, _)| p.starts_with("POST"))
            .count()
    };
    assert_eq!(mints(&api), 1);
    // The next read, within the TTL, reads GitHub again instead of answering a false entry.
    let read = cache.read(&api, &credentials, &target, now).await;
    assert_eq!(read.status, ReadStatus::Ok);
    assert_eq!(read.runners.len(), 1);
    assert_eq!(mints(&api), 2);
}
