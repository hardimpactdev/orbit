//! Integrated end-to-end and negative-control tests for the bounded opt-in GitHub Actions
//! Organization Scale Set proof (`POST /api/v1/ci/scaleset/proof`).
//!
//! Exercises the real Hub HTTP route, validation, Max-1 SQLite + in-memory locks, GitHub App JWT
//! and restricted org token minting, official `actions/scaleset` v0.5.0 wire protocol
//! (`af394d86c0d5024225238b0209043c70193bcfe6`), GitHub REST correlation, durable fail-closed
//! restart recovery and quarantine, libsodium-sealed `ci.scaleset_run` order dispatch, and the
//! real Orbit Agent runner (`orbit_agent::scaleset_runner::execute`) against an in-process
//! synthetic GitHub + Actions Scale Set server and synthetic Incus daemon (`orbit_incus::fake::Fake`).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode, header::AUTHORIZATION},
    response::IntoResponse,
    routing::{delete, get, patch, post},
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{TimeDelta, Utc};
use orbit_agent::scaleset_runner::{self, FINGERPRINT_KEY, IncusTarget};
use orbit_hub_core::db::scaleset::{self as sdb, NewProofRecord, Phase};
use orbit_hub_projects::github::scaleset::{
    ENV_PRIVATE_PROOF_ACTOR, ENV_PRIVATE_PROOF_NODE, PRIVATE_PROOF_APP_ID, PRIVATE_PROOF_EVENT,
    PRIVATE_PROOF_GIT_REF, PRIVATE_PROOF_HEAD_SHA, PRIVATE_PROOF_INSTALLATION_ID,
    PRIVATE_PROOF_JOB_NAME, PRIVATE_PROOF_ORGANIZATION, PRIVATE_PROOF_ORGANIZATION_ID,
    PRIVATE_PROOF_REPOSITORY, PRIVATE_PROOF_REPOSITORY_ID, PRIVATE_PROOF_REPOSITORY_NAME,
    PRIVATE_PROOF_RUN_ATTEMPT, PRIVATE_PROOF_SCALE_SET_NAME, PRIVATE_PROOF_WORKFLOW_PATH,
};

const PRIVATE_PROOF_NODE: &str = "linux-ci-node";
const PRIVATE_PROOF_ACTOR: &str = "ci-operator";

fn ensure_private_proof_env() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        // SAFETY: initialized once before private-proof tests read these test-only env vars.
        unsafe {
            std::env::set_var(ENV_PRIVATE_PROOF_NODE, PRIVATE_PROOF_NODE);
            std::env::set_var(ENV_PRIVATE_PROOF_ACTOR, PRIVATE_PROOF_ACTOR);
        }
    });
}
use orbit_incus::OutputCancel;
use orbit_incus::fake::{ExecReply, Fake};
use orbit_proto::action;
use orbit_proto::scaleset::{
    APPROVED_INSTALLATION_ID, APPROVED_ORGANIZATION, APPROVED_REPOSITORY, APPROVED_REPOSITORY_ID,
    BOOTSTRAP_PATH, CleanupDisposition, CleanupEvidence, OWNER_KEY, OWNER_VALUE, RUN_ID_KEY,
    RUNNER_GID, RUNNER_UID, RUNNER_WORKDIR, RunRequest,
};
use orbit_proto::{ActionError, ActionResult};
use serde_json::{Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

use crate::api::resource_tests::instance_environment::logs;
use crate::api::tests::{
    HubRequests, TestState, assert_operations_hold_none_of, call, finished, operation_count,
    record_serving, state,
};
use crate::bus;
use crate::db;
use orbit_hub_test_support::github::TEST_KEY;

const TEST_NODE: &str = "worker-ci-1";
const IMAGE_ALIAS: &str = "orbit-ci-runner-2.339.0";
const IMAGE_FP: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const WORKFLOW_PATH: &str = ".github/workflows/ci-scaleset-proof.yml";
const GIT_REF: &str = "refs/heads/ci-scaleset-sabre";
const HEAD_SHA: &str = "9f633bb0112233445566778899aabbccddeeff00";
const WORKFLOW_RUN_ID: i64 = 900_123_456;
const RUN_ATTEMPT: u32 = 1;
const JOB_NAME: &str = "scaleset-synthetic-proof";
const JOB_ID: i64 = 777_001;
const RUNNER_REQUEST_ID: i64 = 55_101;
const SCALE_SET_NAME: &str = "orbit-ci-proof-set-1";

// Distinct canary secrets that must NEVER appear in HTTP responses, SQLite tables, wire orders,
// Incus calls, or captured tracing logs.
const CANARY_ORG_TOKEN: &str = "ghs_scaleset_org_runner_secret_canary_7711";
const CANARY_REPO_ADMIN_TOKEN: &str = "ghs_scaleset_repo_admin_secret_canary_1122";
const CANARY_ACTIONS_READ_TOKEN: &str = "ghs_scaleset_repo_read_secret_canary_8822";
const CANARY_REGISTRATION_TOKEN: &str = "A_RUNNER_REG_TOKEN_CANARY_5544332211";
const CANARY_REPO_REG_TOKEN: &str = "A_REPO_RUNNER_REG_TOKEN_CANARY_6655443322";
const CANARY_ADMIN_SIG: &str = "actions_admin_jwt_secret_canary_9933";
const CANARY_QUEUE_TOKEN: &str = "actions_queue_session_secret_canary_4455";
const CANARY_QUEUE_TOKEN_REFRESHED: &str = "actions_queue_session_refreshed_canary_6688";
const CANARY_JIT_CONFIG: &str = "eyJ1cmwiOiJodHRwczovL3BpcGVsaW5lcy5hY3Rpb25zLmdpdGh1YnVzZXJjb250ZW50LmNvbSIsInRva2VuIjoiaml0X3NlY3JldF9jYW5hcnlfNjY3NyJ9";

fn make_admin_jwt(exp_offset_secs: i64) -> String {
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let exp = Utc::now().timestamp() + exp_offset_secs;
    let payload = URL_SAFE_NO_PAD.encode(json!({"exp": exp, "iss": "actions"}).to_string());
    format!("{header}.{payload}.{CANARY_ADMIN_SIG}")
}

fn all_canaries() -> Vec<&'static str> {
    vec![
        "BEGIN RSA PRIVATE KEY",
        CANARY_ORG_TOKEN,
        CANARY_REPO_ADMIN_TOKEN,
        CANARY_ACTIONS_READ_TOKEN,
        CANARY_REGISTRATION_TOKEN,
        CANARY_REPO_REG_TOKEN,
        CANARY_ADMIN_SIG,
        CANARY_QUEUE_TOKEN,
        CANARY_QUEUE_TOKEN_REFRESHED,
        CANARY_JIT_CONFIG,
    ]
}

async fn assert_scaleset_table_holds_no_canaries() {
    let rows: Vec<String> = db::sql(
        "SELECT coalesce(run_id,'') || ' ' || coalesce(scale_set_name,'') || ' ' || \
         coalesce(owner_name,'') || ' ' || coalesce(session_id,'') || ' ' || \
         coalesce(runner_name,'') || ' ' || coalesce(container_name,'') || ' ' || \
         coalesce(order_id,'') || ' ' || coalesce(quarantine_reason,'') \
         FROM ci_scaleset_proofs",
    )
    .unwrap()
    .select()
    .await
    .unwrap()
    .into_iter()
    .map(|r| r.try_get(0).unwrap())
    .collect();
    for row in rows {
        assert_no_canaries("ci_scaleset_proofs SQLite table", &row);
    }
}

#[derive(Debug, Clone)]
struct MockScaleSet {
    id: i64,
    name: String,
    runner_group_id: i64,
    deleted: bool,
}

#[derive(Debug, Clone)]
struct MockSession {
    scale_set_id: i64,
    owner_name: String,
    active_token: String,
    deleted: bool,
}

#[derive(Debug, Clone)]
struct MockRunner {
    id: i64,
    name: String,
    scale_set_id: i64,
    deleted: bool,
}

#[derive(Debug, Clone, Default)]
enum GetByIdMode {
    #[default]
    Normal,
    Return204WhenAbsent,
    Return204Always,
    Return200NullWhenAbsent,
    ReturnMismatchedName(String),
    ReturnMismatchedGroup(i64),
    ReturnMismatchedId(i64),
    RemainPresentAfterDelete,
}

#[derive(Debug, Clone)]
struct MockListOverride {
    status: StatusCode,
    headers: Vec<(String, String)>,
    raw_body: String,
}

#[derive(Debug)]
struct MockGitHubState {
    base_url: String,
    admin_jwt: String,
    installation_id: i64,
    installation_app_id: i64,
    installation_org: String,
    installation_suspended: bool,
    installation_permissions: Value,
    org_token_override_permissions: Option<Value>,
    org_token_expiry_offset_secs: i64,
    override_actions_url: Option<String>,
    override_queue_url: Option<String>,
    emit_utf8_bom: bool,
    expire_first_acquire_once: bool,
    fail_delete_scale_set: bool,
    fail_delete_session: bool,
    fail_get_scale_set_by_id: bool,
    get_scale_set_by_id_mode: GetByIdMode,
    list_group_only_override: Option<MockListOverride>,
    list_by_name_override: Option<MockListOverride>,
    pause_get_by_id: Option<(Arc<Notify>, Arc<Notify>)>,
    omit_runner_scale_set_id_on_get: bool,
    repo_installation_redirect: bool,
    repo_metadata_redirect: bool,
    access_tokens_redirect: bool,
    repo_reg_token_redirect: bool,
    private_repo_response: Value,
    repo_token_override_selection: Option<String>,
    repo_token_override_repositories: Option<Value>,
    repo_token_override_permissions: Option<Value>,
    run_response: Value,
    jobs_response: Value,
    next_scale_set_id: i64,
    next_runner_id: i64,
    scale_sets: BTreeMap<i64, MockScaleSet>,
    sessions: BTreeMap<String, MockSession>,
    runners: BTreeMap<i64, MockRunner>,
    messages: VecDeque<Value>,
    deleted_messages: Vec<i64>,
    acquired_jobs: Vec<(i64, i64)>,
    jit_configs_minted: usize,
    removed_runners: Vec<i64>,
    org_token_requests: Vec<Value>,
    org_installation_calls: usize,
    repo_installation_calls: usize,
    repo_metadata_calls: usize,
    registration_token_calls: usize,
    repo_registration_token_calls: usize,
    runner_registration_calls: usize,
    runner_registration_bodies: Vec<Value>,
    session_refreshes: usize,
    long_poll_max_capacities: Vec<String>,
    poll_wait: Duration,
    session_created: Arc<Notify>,
    message_ready: Arc<Notify>,
    get_by_id_calls: usize,
    list_group_only_calls: usize,
    list_by_name_calls: usize,
    create_scale_set_calls: usize,
    create_session_calls: usize,
    delete_scale_set_calls: Vec<i64>,
    delete_session_calls: Vec<(i64, String)>,
}

impl MockGitHubState {
    fn new(base_url: String) -> Self {
        Self {
            base_url,
            admin_jwt: make_admin_jwt(1800),
            installation_id: APPROVED_INSTALLATION_ID,
            installation_app_id: 77,
            installation_org: APPROVED_ORGANIZATION.to_owned(),
            installation_suspended: false,
            installation_permissions: json!({
                "organization_self_hosted_runners": "write",
                "actions": "read"
            }),
            org_token_override_permissions: None,
            org_token_expiry_offset_secs: 55 * 60,
            override_actions_url: None,
            override_queue_url: None,
            emit_utf8_bom: false,
            expire_first_acquire_once: false,
            fail_delete_scale_set: false,
            fail_delete_session: false,
            fail_get_scale_set_by_id: false,
            get_scale_set_by_id_mode: GetByIdMode::Normal,
            list_group_only_override: None,
            list_by_name_override: None,
            pause_get_by_id: None,
            omit_runner_scale_set_id_on_get: false,
            repo_installation_redirect: false,
            repo_metadata_redirect: false,
            access_tokens_redirect: false,
            repo_reg_token_redirect: false,
            private_repo_response: default_private_repo_response(),
            repo_token_override_selection: None,
            repo_token_override_repositories: None,
            repo_token_override_permissions: None,
            run_response: default_run_response(),
            jobs_response: default_jobs_response(),
            next_scale_set_id: 100,
            next_runner_id: 500,
            scale_sets: BTreeMap::new(),
            sessions: BTreeMap::new(),
            runners: BTreeMap::new(),
            messages: VecDeque::new(),
            deleted_messages: Vec::new(),
            acquired_jobs: Vec::new(),
            jit_configs_minted: 0,
            removed_runners: Vec::new(),
            org_token_requests: Vec::new(),
            org_installation_calls: 0,
            repo_installation_calls: 0,
            repo_metadata_calls: 0,
            registration_token_calls: 0,
            repo_registration_token_calls: 0,
            runner_registration_calls: 0,
            runner_registration_bodies: Vec::new(),
            session_refreshes: 0,
            long_poll_max_capacities: Vec::new(),
            poll_wait: Duration::from_secs(15),
            session_created: Arc::new(Notify::new()),
            message_ready: Arc::new(Notify::new()),
            get_by_id_calls: 0,
            list_group_only_calls: 0,
            list_by_name_calls: 0,
            create_scale_set_calls: 0,
            create_session_calls: 0,
            delete_scale_set_calls: Vec::new(),
            delete_session_calls: Vec::new(),
        }
    }

    fn enqueue_message(&mut self, msg: Value) {
        self.messages.push_back(msg);
        self.message_ready.notify_waiters();
    }

    fn all_owned_sessions_deleted(&self) -> bool {
        !self.sessions.is_empty() && self.sessions.values().all(|s| s.deleted)
    }

    fn all_created_scale_sets_deleted(&self) -> bool {
        self.scale_sets
            .values()
            .filter(|s| s.id >= 100)
            .all(|s| s.deleted)
    }

    fn is_valid_queue_token(&self, token: &str) -> bool {
        self.sessions
            .values()
            .any(|s| !s.deleted && s.active_token == token)
    }
}

fn default_private_repo_response() -> Value {
    json!({
        "id": PRIVATE_PROOF_REPOSITORY_ID,
        "name": PRIVATE_PROOF_REPOSITORY_NAME,
        "full_name": PRIVATE_PROOF_REPOSITORY,
        "private": true,
        "visibility": "private",
        "archived": false,
        "disabled": false,
        "owner": {
            "id": PRIVATE_PROOF_ORGANIZATION_ID,
            "login": PRIVATE_PROOF_ORGANIZATION,
            "type": "Organization"
        }
    })
}

fn default_run_response() -> Value {
    json!({
        "id": WORKFLOW_RUN_ID,
        "run_attempt": RUN_ATTEMPT,
        "path": WORKFLOW_PATH,
        "head_branch": "ci-scaleset-sabre",
        "head_sha": HEAD_SHA,
        "status": "queued",
        "repository": {
            "id": APPROVED_REPOSITORY_ID,
            "full_name": APPROVED_REPOSITORY
        },
        "head_repository": {
            "id": APPROVED_REPOSITORY_ID,
            "full_name": APPROVED_REPOSITORY
        }
    })
}

fn default_jobs_response() -> Value {
    json!({
        "total_count": 1,
        "jobs": [{
            "id": JOB_ID,
            "run_id": WORKFLOW_RUN_ID,
            "run_attempt": RUN_ATTEMPT,
            "head_sha": HEAD_SHA,
            "name": JOB_NAME,
            "status": "queued",
            "labels": [SCALE_SET_NAME]
        }]
    })
}

fn job_available_message(message_id: i64, scale_set_name: &str) -> Value {
    let body = json!([{
        "messageType": "JobAvailable",
        "acquireJobUrl": "https://pipelines.actions.githubusercontent.com/acquire",
        "runnerRequestId": RUNNER_REQUEST_ID,
        "ownerName": APPROVED_ORGANIZATION,
        "repositoryName": "orbit",
        "workflowRunId": WORKFLOW_RUN_ID,
        "jobWorkflowRef": format!("{APPROVED_REPOSITORY}/{WORKFLOW_PATH}@{GIT_REF}"),
        "jobDisplayName": JOB_NAME,
        "requestLabels": [scale_set_name]
    }])
    .to_string();
    json!({
        "messageId": message_id,
        "messageType": "RunnerScaleSetJobMessages",
        "body": body
    })
}

fn job_completed_message(message_id: i64, runner_request_id: i64, result: &str) -> Value {
    job_completed_message_custom(message_id, runner_request_id, Some(result), None, None)
}

fn job_completed_message_custom(
    message_id: i64,
    runner_request_id: i64,
    result: Option<&str>,
    runner_id: Option<i64>,
    runner_name: Option<&str>,
) -> Value {
    let mut entry = json!({
        "messageType": "JobCompleted",
        "runnerRequestId": runner_request_id,
        "requestLabels": null,
        "result": result
    });
    if let Some(id) = runner_id {
        entry["runnerId"] = json!(id);
    }
    if let Some(name) = runner_name {
        entry["runnerName"] = json!(name);
    }
    let body = json!([entry]).to_string();
    json!({
        "messageId": message_id,
        "messageType": "RunnerScaleSetJobMessages",
        "body": body
    })
}

type SharedMock = Arc<Mutex<MockGitHubState>>;

struct SyntheticGitHub {
    base_url: String,
    state: SharedMock,
}

impl SyntheticGitHub {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind synthetic github");
        listener.set_nonblocking(true).expect("nonblocking");
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(MockGitHubState::new(base_url.clone())));
        let router = Router::new()
            .route("/orgs/{org}/installation", get(gh_org_installation))
            .route(
                "/repos/{owner}/{repo}/installation",
                get(gh_repo_installation),
            )
            .route("/repos/{owner}/{repo}", get(gh_repo_metadata))
            .route(
                "/app/installations/{id}/access_tokens",
                post(gh_access_tokens),
            )
            // Official actions/scaleset v0.5.0 two-step registration:
            // 1. POST /orgs/{org}/actions/runners/registration-token (org) OR
            //    POST /repos/{owner}/{repo}/actions/runners/registration-token (repo)
            // 2. POST /actions/runner-registration (RemoteAuth reg token + web org/repo URL + runner_event=register)
            .route(
                "/orgs/{org}/actions/runners/registration-token",
                post(gh_runner_registration_token),
            )
            .route(
                "/repos/{owner}/{repo}/actions/runners/registration-token",
                post(gh_repo_runner_registration_token),
            )
            .route(
                "/actions/runner-registration",
                post(gh_actions_runner_registration),
            )
            .route(
                "/repos/{owner}/{repo}/actions/runs/{run_id}/attempts/{attempt}",
                get(gh_workflow_run),
            )
            .route(
                "/repos/{owner}/{repo}/actions/runs/{run_id}/attempts/{attempt}/jobs",
                get(gh_workflow_jobs),
            )
            .route(
                "/_apis/runtime/runnerscalesets",
                get(ss_list).post(ss_create),
            )
            .route(
                "/_apis/runtime/runnerscalesets/{id}",
                get(ss_get_by_id).delete(ss_delete),
            )
            .route(
                "/_apis/runtime/runnerscalesets/{id}/sessions",
                post(ss_create_session),
            )
            .route(
                "/_apis/runtime/runnerscalesets/{id}/sessions/{session_id}",
                patch(ss_refresh_session).delete(ss_delete_session),
            )
            .route(
                "/_apis/runtime/runnerscalesets/{id}/acquirejobs",
                post(ss_acquire_jobs),
            )
            .route(
                "/_apis/runtime/runnerscalesets/{id}/generatejitconfig",
                post(ss_generate_jit),
            )
            .route("/_apis/runtime/messages", get(ss_get_message))
            .route("/_apis/runtime/messages/{id}", delete(ss_delete_message))
            .route(
                "/_apis/distributedtask/pools/0/agents",
                get(ss_get_runner_by_name),
            )
            .route(
                "/_apis/distributedtask/pools/0/agents/{runner_id}",
                get(ss_get_runner).delete(ss_remove_runner),
            )
            .with_state(Arc::clone(&state));

        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Self { base_url, state }
    }
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
}

fn remote_auth_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("RemoteAuth "))
}

fn json_with_optional_bom(status: StatusCode, body: Value, bom: bool) -> axum::response::Response {
    let mut bytes = if bom {
        b"\xef\xbb\xbf".to_vec()
    } else {
        Vec::new()
    };
    bytes.extend_from_slice(body.to_string().as_bytes());
    (status, [("content-type", "application/json")], bytes).into_response()
}

async fn gh_org_installation(
    State(mock): State<SharedMock>,
    Path(_org): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let jwt = bearer_token(&headers).ok_or(StatusCode::UNAUTHORIZED)?;
    if jwt.split('.').count() != 3 {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let mut st = mock.lock().unwrap();
    st.org_installation_calls += 1;
    Ok(Json(json!({
        "id": st.installation_id,
        "app_id": st.installation_app_id,
        "account": {
            "id": PRIVATE_PROOF_ORGANIZATION_ID,
            "login": st.installation_org,
            "type": "Organization"
        },
        "suspended_at": if st.installation_suspended {
            json!("2026-01-01T00:00:00Z")
        } else {
            Value::Null
        },
        "permissions": st.installation_permissions
    })))
}

async fn gh_repo_installation(
    State(mock): State<SharedMock>,
    Path((owner, repo)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<axum::response::Response, StatusCode> {
    let jwt = bearer_token(&headers).ok_or(StatusCode::UNAUTHORIZED)?;
    if jwt.split('.').count() != 3 {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let mut st = mock.lock().unwrap();
    st.repo_installation_calls += 1;
    if st.repo_installation_redirect {
        return Ok((
            StatusCode::MOVED_PERMANENTLY,
            [("location", "https://evil.example")],
        )
            .into_response());
    }
    if !owner.eq_ignore_ascii_case(PRIVATE_PROOF_ORGANIZATION)
        || !repo.eq_ignore_ascii_case(PRIVATE_PROOF_REPOSITORY_NAME)
    {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(Json(json!({
        "id": st.installation_id,
        "app_id": st.installation_app_id,
        "account": {
            "id": PRIVATE_PROOF_ORGANIZATION_ID,
            "login": st.installation_org,
            "type": "Organization"
        },
        "suspended_at": if st.installation_suspended {
            json!("2026-01-01T00:00:00Z")
        } else {
            Value::Null
        },
        "permissions": st.installation_permissions
    }))
    .into_response())
}

async fn gh_repo_metadata(
    State(mock): State<SharedMock>,
    Path((owner, repo)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<axum::response::Response, StatusCode> {
    if !matches!(
        bearer_token(&headers),
        Some(CANARY_REPO_ADMIN_TOKEN | CANARY_ACTIONS_READ_TOKEN)
    ) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let mut st = mock.lock().unwrap();
    st.repo_metadata_calls += 1;
    if st.repo_metadata_redirect {
        return Ok((StatusCode::FOUND, [("location", "https://evil.example")]).into_response());
    }
    if !owner.eq_ignore_ascii_case(PRIVATE_PROOF_ORGANIZATION)
        || !repo.eq_ignore_ascii_case(PRIVATE_PROOF_REPOSITORY_NAME)
    {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(Json(st.private_repo_response.clone()).into_response())
}

async fn gh_access_tokens(
    State(mock): State<SharedMock>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<axum::response::Response, StatusCode> {
    let jwt = bearer_token(&headers).ok_or(StatusCode::UNAUTHORIZED)?;
    if jwt.split('.').count() != 3 {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let mut st = mock.lock().unwrap();
    if st.access_tokens_redirect {
        return Ok((
            StatusCode::TEMPORARY_REDIRECT,
            [("location", "https://evil.example")],
        )
            .into_response());
    }
    if id != st.installation_id {
        return Err(StatusCode::NOT_FOUND);
    }
    st.org_token_requests.push(body.clone());
    let expires = (Utc::now() + TimeDelta::seconds(st.org_token_expiry_offset_secs)).to_rfc3339();
    if body.get("repository_ids").is_some() {
        let is_repo_admin = body["permissions"]["administration"] == "write";
        let token = if is_repo_admin {
            CANARY_REPO_ADMIN_TOKEN
        } else {
            CANARY_ACTIONS_READ_TOKEN
        };
        let permissions = st
            .repo_token_override_permissions
            .clone()
            .unwrap_or_else(|| {
                let mut map = body["permissions"].as_object().cloned().unwrap_or_default();
                map.insert("metadata".to_owned(), json!("read"));
                Value::Object(map)
            });
        let selection = st
            .repo_token_override_selection
            .clone()
            .unwrap_or_else(|| "selected".to_owned());
        let repositories = st
            .repo_token_override_repositories
            .clone()
            .unwrap_or_else(|| json!([st.private_repo_response.clone()]));
        return Ok((
            StatusCode::CREATED,
            Json(json!({
                "token": token,
                "expires_at": expires,
                "permissions": permissions,
                "repository_selection": selection,
                "repositories": repositories
            })),
        )
            .into_response());
    }
    let is_org_runner = body["permissions"]["organization_self_hosted_runners"] == "write";
    let token = if is_org_runner {
        CANARY_ORG_TOKEN
    } else {
        CANARY_ACTIONS_READ_TOKEN
    };
    let permissions = if is_org_runner {
        st.org_token_override_permissions
            .clone()
            .unwrap_or_else(|| body["permissions"].clone())
    } else {
        body["permissions"].clone()
    };
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "token": token,
            "expires_at": expires,
            "permissions": permissions
        })),
    )
        .into_response())
}

async fn gh_runner_registration_token(
    State(mock): State<SharedMock>,
    Path(org): Path<String>,
    headers: HeaderMap,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    if bearer_token(&headers) != Some(CANARY_ORG_TOKEN) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let mut st = mock.lock().unwrap();
    if !org.eq_ignore_ascii_case(&st.installation_org) {
        return Err(StatusCode::NOT_FOUND);
    }
    st.registration_token_calls += 1;
    let expires = (Utc::now() + TimeDelta::seconds(st.org_token_expiry_offset_secs)).to_rfc3339();
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "token": CANARY_REGISTRATION_TOKEN,
            "expires_at": expires
        })),
    ))
}

async fn gh_repo_runner_registration_token(
    State(mock): State<SharedMock>,
    Path((owner, repo)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<axum::response::Response, StatusCode> {
    if bearer_token(&headers) != Some(CANARY_REPO_ADMIN_TOKEN) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let mut st = mock.lock().unwrap();
    if st.repo_reg_token_redirect {
        return Ok((StatusCode::FOUND, [("location", "https://evil.example")]).into_response());
    }
    if !owner.eq_ignore_ascii_case(PRIVATE_PROOF_ORGANIZATION)
        || !repo.eq_ignore_ascii_case(PRIVATE_PROOF_REPOSITORY_NAME)
    {
        return Err(StatusCode::NOT_FOUND);
    }
    st.repo_registration_token_calls += 1;
    let expires = (Utc::now() + TimeDelta::seconds(st.org_token_expiry_offset_secs)).to_rfc3339();
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "token": CANARY_REPO_REG_TOKEN,
            "expires_at": expires
        })),
    )
        .into_response())
}

async fn gh_actions_runner_registration(
    State(mock): State<SharedMock>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<axum::response::Response, StatusCode> {
    let mut st = mock.lock().unwrap();
    let expected_url = match remote_auth_token(&headers) {
        Some(CANARY_REGISTRATION_TOKEN) => format!("{}/{}", st.base_url, st.installation_org),
        Some(CANARY_REPO_REG_TOKEN) => {
            format!(
                "{}/{}/{}",
                st.base_url, PRIVATE_PROOF_ORGANIZATION, PRIVATE_PROOF_REPOSITORY_NAME
            )
        }
        _ => return Err(StatusCode::UNAUTHORIZED),
    };
    if body["url"].as_str() != Some(expected_url.as_str())
        || body["runner_event"].as_str() != Some("register")
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    st.runner_registration_calls += 1;
    st.runner_registration_bodies.push(body);
    let url = st
        .override_actions_url
        .clone()
        .unwrap_or_else(|| st.base_url.clone());
    let bom = st.emit_utf8_bom;
    let admin_jwt = st.admin_jwt.clone();
    Ok(json_with_optional_bom(
        StatusCode::CREATED,
        json!({
            "url": url,
            "token": admin_jwt,
            "token_schema": "OAuthAccessToken"
        }),
        bom,
    ))
}

async fn gh_workflow_run(
    State(mock): State<SharedMock>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    if bearer_token(&headers) != Some(CANARY_ACTIONS_READ_TOKEN) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(Json(mock.lock().unwrap().run_response.clone()))
}

async fn gh_workflow_jobs(
    State(mock): State<SharedMock>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    if bearer_token(&headers) != Some(CANARY_ACTIONS_READ_TOKEN) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(Json(mock.lock().unwrap().jobs_response.clone()))
}

async fn ss_list(
    State(mock): State<SharedMock>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<axum::response::Response, StatusCode> {
    let mut st = mock.lock().unwrap();
    if bearer_token(&headers) != Some(st.admin_jwt.as_str()) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if q.get("api-version").map(String::as_str) != Some("6.0-preview") {
        return Err(StatusCode::BAD_REQUEST);
    }
    // actions/scaleset v0.5.0 client.go:431-493 sends runnerGroupId (and optional name).
    let group_id: i64 = q
        .get("runnerGroupId")
        .and_then(|v| v.parse().ok())
        .ok_or(StatusCode::BAD_REQUEST)?;
    let name_filter = q.get("name").map(String::as_str);
    let override_resp = if name_filter.is_some() {
        st.list_by_name_calls += 1;
        st.list_by_name_override.clone()
    } else {
        st.list_group_only_calls += 1;
        st.list_group_only_override.clone()
    };
    if let Some(ov) = override_resp {
        let mut builder = axum::response::Response::builder()
            .status(ov.status)
            .header("content-type", "application/json");
        for (k, v) in ov.headers {
            builder = builder.header(k, v);
        }
        return Ok(builder.body(axum::body::Body::from(ov.raw_body)).unwrap());
    }
    let list: Vec<Value> = st
        .scale_sets
        .values()
        .filter(|s| {
            !s.deleted && s.runner_group_id == group_id && name_filter.is_none_or(|n| s.name == n)
        })
        .map(|s| {
            json!({
                "id": s.id,
                "name": s.name,
                "runnerGroupId": s.runner_group_id,
                "labels": [{ "name": s.name, "type": "System" }]
            })
        })
        .collect();
    let bom = st.emit_utf8_bom;
    Ok(json_with_optional_bom(
        StatusCode::OK,
        json!({ "count": list.len(), "value": list }),
        bom,
    ))
}

async fn ss_get_by_id(
    State(mock): State<SharedMock>,
    Path(id): Path<i64>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<axum::response::Response, StatusCode> {
    let pause = {
        let mut st = mock.lock().unwrap();
        if bearer_token(&headers) != Some(st.admin_jwt.as_str()) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        if q.get("api-version").map(String::as_str) != Some("6.0-preview") {
            return Err(StatusCode::BAD_REQUEST);
        }
        st.get_by_id_calls += 1;
        st.pause_get_by_id.clone()
    };
    if let Some((entered, resume)) = pause {
        entered.notify_waiters();
        resume.notified().await;
    }
    let st = mock.lock().unwrap();
    if st.fail_get_scale_set_by_id {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    match &st.get_scale_set_by_id_mode {
        GetByIdMode::Return204Always => {
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
        GetByIdMode::ReturnMismatchedName(other_name) => {
            return Ok(Json(json!({
                "id": id,
                "name": other_name,
                "runnerGroupId": 1,
                "labels": [{ "name": other_name, "type": "System" }]
            }))
            .into_response());
        }
        GetByIdMode::ReturnMismatchedGroup(other_group) => {
            let name = st
                .scale_sets
                .get(&id)
                .map_or(PRIVATE_PROOF_SCALE_SET_NAME, |s| s.name.as_str());
            return Ok(Json(json!({
                "id": id,
                "name": name,
                "runnerGroupId": other_group,
                "labels": [{ "name": name, "type": "System" }]
            }))
            .into_response());
        }
        GetByIdMode::ReturnMismatchedId(other_id) => {
            let name = st
                .scale_sets
                .get(&id)
                .map_or(PRIVATE_PROOF_SCALE_SET_NAME, |s| s.name.as_str());
            return Ok(Json(json!({
                "id": other_id,
                "name": name,
                "runnerGroupId": 1,
                "labels": [{ "name": name, "type": "System" }]
            }))
            .into_response());
        }
        GetByIdMode::RemainPresentAfterDelete => {
            if let Some(set) = st.scale_sets.get(&id) {
                return Ok(Json(json!({
                    "id": set.id,
                    "name": set.name,
                    "runnerGroupId": set.runner_group_id,
                    "labels": [{ "name": set.name, "type": "System" }]
                }))
                .into_response());
            }
        }
        GetByIdMode::Normal
        | GetByIdMode::Return204WhenAbsent
        | GetByIdMode::Return200NullWhenAbsent => {}
    }
    let Some(set) = st.scale_sets.get(&id).filter(|s| !s.deleted) else {
        return match st.get_scale_set_by_id_mode {
            GetByIdMode::Return204WhenAbsent => Ok(StatusCode::NO_CONTENT.into_response()),
            GetByIdMode::Return200NullWhenAbsent => Ok(Json(Value::Null).into_response()),
            _ => Err(StatusCode::NOT_FOUND),
        };
    };
    Ok(Json(json!({
        "id": set.id,
        "name": set.name,
        "runnerGroupId": set.runner_group_id,
        "labels": [{ "name": set.name, "type": "System" }]
    }))
    .into_response())
}

async fn ss_create(
    State(mock): State<SharedMock>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, StatusCode> {
    let mut st = mock.lock().unwrap();
    if bearer_token(&headers) != Some(st.admin_jwt.as_str()) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if q.get("api-version").map(String::as_str) != Some("6.0-preview") {
        return Err(StatusCode::BAD_REQUEST);
    }
    // Official actions/scaleset v0.5.0 types.go:87 uses PascalCase "RunnerSetting".
    assert_eq!(
        body["RunnerSetting"]["disableUpdate"], true,
        "Scale Set create must send RunnerSetting.disableUpdate=true: {body}"
    );
    assert!(
        body.get("runnerSetting").is_none(),
        "must not send lowercase runnerSetting: {body}"
    );
    let name = body["name"]
        .as_str()
        .ok_or(StatusCode::BAD_REQUEST)?
        .to_owned();
    let runner_group_id = body["runnerGroupId"]
        .as_i64()
        .ok_or(StatusCode::BAD_REQUEST)?;
    if st.scale_sets.values().any(|s| !s.deleted && s.name == name) {
        return Err(StatusCode::CONFLICT);
    }
    st.create_scale_set_calls += 1;
    let id = st.next_scale_set_id;
    st.next_scale_set_id += 1;
    st.scale_sets.insert(
        id,
        MockScaleSet {
            id,
            name: name.clone(),
            runner_group_id,
            deleted: false,
        },
    );
    Ok(Json(json!({
        "id": id,
        "name": name,
        "runnerGroupId": runner_group_id,
        "labels": [{ "name": name, "type": "System" }]
    })))
}

async fn ss_delete(
    State(mock): State<SharedMock>,
    Path(id): Path<i64>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> StatusCode {
    let mut st = mock.lock().unwrap();
    if bearer_token(&headers) != Some(st.admin_jwt.as_str()) {
        return StatusCode::UNAUTHORIZED;
    }
    if q.get("api-version").map(String::as_str) != Some("6.0-preview") {
        return StatusCode::BAD_REQUEST;
    }
    if st.fail_delete_scale_set {
        return StatusCode::INTERNAL_SERVER_ERROR;
    }
    st.delete_scale_set_calls.push(id);
    if let Some(set) = st.scale_sets.get_mut(&id) {
        set.deleted = true;
        StatusCode::NO_CONTENT
    } else {
        StatusCode::NOT_FOUND
    }
}

async fn ss_create_session(
    State(mock): State<SharedMock>,
    Path(id): Path<i64>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, StatusCode> {
    let mut st = mock.lock().unwrap();
    if bearer_token(&headers) != Some(st.admin_jwt.as_str()) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if q.get("api-version").map(String::as_str) != Some("6.0-preview") {
        return Err(StatusCode::BAD_REQUEST);
    }
    // Official actions/scaleset v0.5.0 session_client.go:47-51 sends ONLY {"ownerName": ...}.
    let obj = body.as_object().ok_or(StatusCode::BAD_REQUEST)?;
    assert_eq!(
        obj.keys().collect::<Vec<_>>(),
        vec!["ownerName"],
        "create session body must carry only ownerName: {body}"
    );
    let owner_name = obj["ownerName"]
        .as_str()
        .ok_or(StatusCode::BAD_REQUEST)?
        .to_owned();
    assert!(owner_name.starts_with("orbit-hub-"), "{owner_name}");
    assert_eq!(headers["user-agent"], "actions-scaleset/0.5.0 orbit-hub");
    st.create_session_calls += 1;
    let session_id = Uuid::new_v4().to_string();
    st.sessions.insert(
        session_id.clone(),
        MockSession {
            scale_set_id: id,
            owner_name: owner_name.clone(),
            active_token: CANARY_QUEUE_TOKEN.to_owned(),
            deleted: false,
        },
    );
    let queue_url = st.override_queue_url.clone().unwrap_or_else(|| {
        format!(
            "{}/_apis/runtime/messages?sessionId={session_id}&api-version=6.0-preview",
            st.base_url
        )
    });
    st.session_created.notify_waiters();
    Ok(Json(json!({
        "sessionId": session_id,
        "ownerName": owner_name,
        "messageQueueUrl": queue_url,
        "messageQueueAccessToken": CANARY_QUEUE_TOKEN
    })))
}

async fn ss_refresh_session(
    State(mock): State<SharedMock>,
    Path((scale_set_id, session_id)): Path<(i64, String)>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let mut st = mock.lock().unwrap();
    if bearer_token(&headers) != Some(st.admin_jwt.as_str()) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if q.get("api-version").map(String::as_str) != Some("6.0-preview") {
        return Err(StatusCode::BAD_REQUEST);
    }
    let base_url = st.base_url.clone();
    let Some(sess) = st.sessions.get_mut(&session_id) else {
        return Err(StatusCode::NOT_FOUND);
    };
    if sess.scale_set_id != scale_set_id || sess.deleted {
        return Err(StatusCode::NOT_FOUND);
    }
    sess.active_token = CANARY_QUEUE_TOKEN_REFRESHED.to_owned();
    let owner_name = sess.owner_name.clone();
    st.session_refreshes += 1;
    let queue_url =
        format!("{base_url}/_apis/runtime/messages?sessionId={session_id}&api-version=6.0-preview");
    Ok(Json(json!({
        "sessionId": session_id,
        "ownerName": owner_name,
        "messageQueueUrl": queue_url,
        "messageQueueAccessToken": CANARY_QUEUE_TOKEN_REFRESHED
    })))
}

async fn ss_delete_session(
    State(mock): State<SharedMock>,
    Path((scale_set_id, session_id)): Path<(i64, String)>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> StatusCode {
    let mut st = mock.lock().unwrap();
    if bearer_token(&headers) != Some(st.admin_jwt.as_str()) {
        return StatusCode::UNAUTHORIZED;
    }
    if q.get("api-version").map(String::as_str) != Some("6.0-preview") {
        return StatusCode::BAD_REQUEST;
    }
    if st.fail_delete_session {
        return StatusCode::INTERNAL_SERVER_ERROR;
    }
    st.delete_session_calls
        .push((scale_set_id, session_id.clone()));
    if let Some(sess) = st.sessions.get_mut(&session_id)
        && sess.scale_set_id == scale_set_id
    {
        sess.deleted = true;
        return StatusCode::NO_CONTENT;
    }
    StatusCode::NOT_FOUND
}

async fn ss_get_message(
    State(mock): State<SharedMock>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<axum::response::Response, StatusCode> {
    // Official actions/scaleset v0.5.0 session_client.go:149-163:
    // - maxCapacity MUST be in X-ScaleSetMaxCapacity header, NEVER in query string!
    assert!(
        !q.contains_key("maxCapacity"),
        "maxCapacity must NOT be sent as a query parameter: {q:?}"
    );
    let cap = headers
        .get("X-ScaleSetMaxCapacity")
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::BAD_REQUEST)?
        .to_owned();

    let token = bearer_token(&headers).ok_or(StatusCode::UNAUTHORIZED)?;
    let (notify, bom, poll_wait) = {
        let mut st = mock.lock().unwrap();
        if !st.is_valid_queue_token(token) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        st.long_poll_max_capacities.push(cap);
        if let Some(msg) = st.messages.pop_front() {
            return Ok(json_with_optional_bom(
                StatusCode::OK,
                msg,
                st.emit_utf8_bom,
            ));
        }
        (
            Arc::clone(&st.message_ready),
            st.emit_utf8_bom,
            st.poll_wait,
        )
    };
    let _ = tokio::time::timeout(poll_wait, notify.notified()).await;
    let mut st = mock.lock().unwrap();
    if let Some(msg) = st.messages.pop_front() {
        Ok(json_with_optional_bom(StatusCode::OK, msg, bom))
    } else {
        Err(StatusCode::ACCEPTED)
    }
}

async fn ss_delete_message(
    State(mock): State<SharedMock>,
    Path(message_id): Path<i64>,
    headers: HeaderMap,
) -> StatusCode {
    let Some(token) = bearer_token(&headers) else {
        return StatusCode::UNAUTHORIZED;
    };
    let mut st = mock.lock().unwrap();
    if !st.is_valid_queue_token(token) {
        return StatusCode::UNAUTHORIZED;
    }
    st.deleted_messages.push(message_id);
    StatusCode::NO_CONTENT
}

async fn ss_acquire_jobs(
    State(mock): State<SharedMock>,
    Path(id): Path<i64>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    Json(ids): Json<Vec<i64>>,
) -> Result<Json<Value>, StatusCode> {
    if q.get("api-version").map(String::as_str) != Some("6.0-preview") {
        return Err(StatusCode::BAD_REQUEST);
    }
    // Official actions/scaleset v0.5.0 session_client.go:291:
    // acquirejobs MUST authenticate with session.messageQueueAccessToken, NOT admin JWT!
    let token = bearer_token(&headers).ok_or(StatusCode::UNAUTHORIZED)?;
    let mut st = mock.lock().unwrap();
    if token == st.admin_jwt {
        panic!("acquirejobs used admin JWT instead of session messageQueueAccessToken!");
    }
    if !st.is_valid_queue_token(token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if st.expire_first_acquire_once {
        st.expire_first_acquire_once = false;
        return Err(StatusCode::UNAUTHORIZED);
    }
    for req_id in &ids {
        st.acquired_jobs.push((id, *req_id));
    }
    Ok(Json(json!({ "count": ids.len(), "value": ids })))
}

async fn ss_generate_jit(
    State(mock): State<SharedMock>,
    Path(scale_set_id): Path<i64>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, StatusCode> {
    let mut st = mock.lock().unwrap();
    if bearer_token(&headers) != Some(st.admin_jwt.as_str()) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if q.get("api-version").map(String::as_str) != Some("6.0-preview") {
        return Err(StatusCode::BAD_REQUEST);
    }
    assert_eq!(body["workFolder"], "_work");
    let name = body["name"]
        .as_str()
        .ok_or(StatusCode::BAD_REQUEST)?
        .to_owned();
    st.jit_configs_minted += 1;
    let runner_id = st.next_runner_id;
    st.next_runner_id += 1;
    st.runners.insert(
        runner_id,
        MockRunner {
            id: runner_id,
            name: name.clone(),
            scale_set_id,
            deleted: false,
        },
    );
    Ok(Json(json!({
        "runner": {
            "id": runner_id,
            "name": name,
            "runnerScaleSetId": scale_set_id
        },
        "encodedJITConfig": CANARY_JIT_CONFIG
    })))
}

async fn ss_get_runner(
    State(mock): State<SharedMock>,
    Path(runner_id): Path<i64>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let st = mock.lock().unwrap();
    if bearer_token(&headers) != Some(st.admin_jwt.as_str()) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if q.get("api-version").map(String::as_str) != Some("6.0-preview") {
        return Err(StatusCode::BAD_REQUEST);
    }
    let Some(runner) = st.runners.get(&runner_id).filter(|r| !r.deleted) else {
        return Err(StatusCode::NOT_FOUND);
    };
    if st.omit_runner_scale_set_id_on_get {
        return Ok(Json(json!({
            "id": runner.id,
            "name": runner.name
        })));
    }
    Ok(Json(json!({
        "id": runner.id,
        "name": runner.name,
        "runnerScaleSetId": runner.scale_set_id
    })))
}

async fn ss_get_runner_by_name(
    State(mock): State<SharedMock>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let st = mock.lock().unwrap();
    if bearer_token(&headers) != Some(st.admin_jwt.as_str()) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if q.get("api-version").map(String::as_str) != Some("6.0-preview") {
        return Err(StatusCode::BAD_REQUEST);
    }
    let agent_name = q
        .get("agentName")
        .map(String::as_str)
        .ok_or(StatusCode::BAD_REQUEST)?;
    let list: Vec<Value> = st
        .runners
        .values()
        .filter(|r| !r.deleted && r.name == agent_name)
        .map(|r| {
            json!({
                "id": r.id,
                "name": r.name,
                "runnerScaleSetId": r.scale_set_id
            })
        })
        .collect();
    Ok(Json(json!({ "count": list.len(), "value": list })))
}

async fn ss_remove_runner(
    State(mock): State<SharedMock>,
    Path(runner_id): Path<i64>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> StatusCode {
    let mut st = mock.lock().unwrap();
    if bearer_token(&headers) != Some(st.admin_jwt.as_str()) {
        return StatusCode::UNAUTHORIZED;
    }
    if q.get("api-version").map(String::as_str) != Some("6.0-preview") {
        return StatusCode::BAD_REQUEST;
    }
    if let Some(runner) = st.runners.get_mut(&runner_id)
        && !runner.deleted
    {
        runner.deleted = true;
        st.removed_runners.push(runner_id);
        return StatusCode::NO_CONTENT;
    }
    StatusCode::NOT_FOUND
}

fn setup_fake_incus(runner_exit_code: i64) -> (Arc<Fake>, tempfile::TempDir, IncusTarget) {
    let fake = Arc::new(Fake::new());
    let state_tmp = tempfile::tempdir().expect("state tempdir");
    fake.insert(
        "/1.0/projects/orbit-instances",
        json!({
            "name": "orbit-instances",
            "config": {
                "features.profiles": "true",
                "features.images": "true",
                "restricted": "true",
                "restricted.containers.privilege": "isolated"
            }
        }),
    );
    fake.insert(
        "/1.0/storage-pools/orbit-instances",
        json!({"name": "orbit-instances", "driver": "btrfs", "config": {}}),
    );
    fake.insert(
        &format!("/1.0/images/aliases/{IMAGE_ALIAS}?project=orbit-instances"),
        json!({"name": IMAGE_ALIAS, "target": IMAGE_FP}),
    );
    fake.insert(
        &format!("/1.0/images/{IMAGE_FP}?project=orbit-instances"),
        json!({"fingerprint": IMAGE_FP}),
    );
    fake.on_exec(move |_instance, argv| {
        if argv.first().map(String::as_str) == Some("mv") {
            return ExecReply {
                code: 0,
                stdout: Vec::new(),
                stderr: Vec::new(),
            };
        }
        ExecReply {
            code: runner_exit_code,
            stdout: format!(
                "Runner 2.339.0 started\nACTIONS_RUNNER_INPUT_JITCONFIG={CANARY_JIT_CONFIG}\n"
            )
            .into_bytes(),
            stderr: format!("token={CANARY_ORG_TOKEN}\n").into_bytes(),
        }
    });
    let target = IncusTarget {
        socket: Some(fake.socket()),
        prefix: "orbit".into(),
        project: "orbit-instances".into(),
        pool: "orbit-instances".into(),
        bridge: "orbitinst0".into(),
        bridge_gateway: Ipv4Addr::new(10, 253, 0, 1),
        isolated: true,
        state_dir: state_tmp.path().join("ci-scaleset"),
    };
    (fake, state_tmp, target)
}

fn build_app_with_receipt(
    gh: &SyntheticGitHub,
    handler: impl Fn(&str, &str, &Value) -> ActionResult + Send + Sync + 'static,
) -> laravel::Application {
    let api = gh.base_url.clone();
    let handler = Arc::new(handler);
    crate::app::testing_builder(move |s| {
        s.github_api = api.clone().into();
        let h = Arc::clone(&handler);
        let agent =
            bus::fake::Agent::new_with_receipt(move |node, kind, params| h(node, kind, params));
        s.bus = Arc::new(bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
    .create()
}

fn build_app(
    gh: &SyntheticGitHub,
    target: IncusTarget,
    emit_job_completed_on_success: bool,
) -> laravel::Application {
    let gh_state = Arc::clone(&gh.state);
    build_app_with_receipt(gh, move |_node, kind, params| {
        assert_eq!(kind, action::CI_SCALESET_RUN);
        let req: RunRequest = match serde_json::from_value(params.clone()) {
            Ok(req) => req,
            Err(err) => {
                return ActionResult::failure(
                    Uuid::nil(),
                    ActionError::coded("ci.scaleset_input_invalid", err.to_string()),
                );
            }
        };
        let outcome = scaleset_runner::execute(&target, &req, &OutputCancel::default());
        if emit_job_completed_on_success
            && let Ok(res) = &outcome
            && res.exit_code == 0
        {
            gh_state
                .lock()
                .unwrap()
                .enqueue_message(job_completed_message(99, RUNNER_REQUEST_ID, "succeeded"));
        }
        scaleset_runner::to_action_result(Uuid::nil(), outcome)
    })
}

async fn seed_fleet_and_app(s: &TestState, store_github_app: bool) {
    record_serving().await;
    let now = Utc::now();
    db::insert_node(TEST_NODE, "10.44.0.55", &[], now)
        .await
        .unwrap();
    db::set_role(TEST_NODE, "app-dev", "active", now)
        .await
        .unwrap();
    let agent = s.bus.agent().unwrap();
    db::record_seal_key(TEST_NODE, &agent.seal_key(TEST_NODE))
        .await
        .unwrap();
    crate::presence::test_seen(TEST_NODE, "0.1.0", now)
        .await
        .unwrap();
    if store_github_app {
        let identity = db::github::Identity {
            app_id: 77,
            slug: "orbit-nckrtl".into(),
            name: "Orbit Nckrtl".into(),
            owner: APPROVED_ORGANIZATION.into(),
            owner_type: db::github::OwnerType::Organization,
            url: "https://github.com/apps/orbit-nckrtl".into(),
        };
        assert!(
            db::github::insert_app(&identity, TEST_KEY, None, None, now)
                .await
                .unwrap()
        );
    }
}

fn valid_proof_body() -> Value {
    json!({
        "node": TEST_NODE,
        "scale_set_name": SCALE_SET_NAME,
        "organization": APPROVED_ORGANIZATION,
        "installation_id": APPROVED_INSTALLATION_ID,
        "repository": APPROVED_REPOSITORY,
        "repository_id": APPROVED_REPOSITORY_ID,
        "workflow_path": WORKFLOW_PATH,
        "git_ref": GIT_REF,
        "head_sha": HEAD_SHA,
        "run_id": WORKFLOW_RUN_ID,
        "run_attempt": RUN_ATTEMPT,
        "job_name": JOB_NAME,
        "job_id": JOB_ID,
        "image_alias": IMAGE_ALIAS,
        "image_fingerprint": IMAGE_FP,
        "wait_timeout_seconds": 10,
        "job_timeout_seconds": 30,
        "teardown_timeout_seconds": 15
    })
}

fn assert_no_canaries(where_: &str, text: &str) {
    for secret in all_canaries() {
        assert!(
            !text.contains(secret),
            "secret canary leaked into {where_}: {secret}"
        );
    }
}

async fn finished_within(state: &TestState, id: &str, max_wait: Duration) -> Value {
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        let (_, body) = call(
            state,
            Method::GET,
            &format!("/api/v1/operations/{id}"),
            None,
        )
        .await;
        if body["data"]["status"] != "running" && body["data"]["status"] != "queued" {
            return body["data"].clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "operation {id} did not settle within {max_wait:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn integrated_single_job_proof_succeeds_end_to_end_with_v050_protocol_sealed_order_redaction_and_verified_teardown()
 {
    let log_buf = logs();
    let log_start = log_buf.lock().unwrap().len();

    let gh = SyntheticGitHub::start();
    {
        let mut st = gh.state.lock().unwrap();
        // Exercise small clock skew (Hub 2m behind GitHub), UTF-8 BOM stripping, and 401 session
        // refresh on acquirejobs!
        st.org_token_expiry_offset_secs = 3600 + 120;
        st.emit_utf8_bom = true;
        st.expire_first_acquire_once = true;
        st.enqueue_message(job_available_message(1, SCALE_SET_NAME));
    }
    let (fake_incus, _tmp, target) = setup_fake_incus(0);
    let app = build_app(&gh, target, true);

    app.scope(async || {
        let s = state(&app).await;
        seed_fleet_and_app(&s, true).await;

        let (status, accepted_body) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/proof",
            Some(valid_proof_body()),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted_body}");
        assert_no_canaries("POST accepted response", &accepted_body.to_string());
        let op_id = accepted_body["data"]["id"].as_str().unwrap().to_owned();

        let op = finished(&s, &op_id).await;
        assert_eq!(op["status"], "succeeded", "{op}");
        assert_no_canaries("GET operation response", &op.to_string());

        let result = &op["result"];
        assert_eq!(result["node"], TEST_NODE);
        assert_eq!(result["scale_set_name"], SCALE_SET_NAME);
        assert_eq!(result["runner_request_id"], RUNNER_REQUEST_ID);
        assert_eq!(result["job_id"], JOB_ID);
        assert_eq!(result["job_name"], JOB_NAME);
        assert_eq!(result["job_result"], "succeeded");
        assert_eq!(result["teardown_verified"], true);
        assert_eq!(result["runner"]["exit_code"], 0);
        assert_eq!(result["runner"]["cleanup_verified"], true);
        assert!(
            result["runner"]["output_tail"]
                .as_str()
                .unwrap()
                .contains("Runner 2.339.0 started")
        );

        // Durable proof record settled to `cleaned` with both cleanups verified.
        let proof_row = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
        assert_eq!(proof_row.phase, Phase::Cleaned);
        assert!(proof_row.hub_cleanup_verified);
        assert!(proof_row.agent_cleanup_verified);
        assert!(sdb::active_or_quarantined().await.unwrap().is_none());
        assert_eq!(
            proof_row.owner_name,
            format!("orbit-hub-{}", proof_row.run_id)
        );

        // Verify official v0.5.0 auth & protocol invariants.
        {
            let st = gh.state.lock().unwrap();
            assert!(
                st.sessions
                    .values()
                    .all(|session| session.owner_name == proof_row.owner_name)
            );
            assert_eq!(st.org_token_requests.len(), 2);
            assert_eq!(
                st.org_token_requests[0],
                json!({"permissions": {"organization_self_hosted_runners": "write"}})
            );
            assert_eq!(
                st.org_token_requests[1],
                json!({"repositories": ["orbit"], "permissions": {"actions": "read"}})
            );
            assert_eq!(st.registration_token_calls, 1);
            assert_eq!(st.runner_registration_calls, 1);
            assert_eq!(
                st.runner_registration_bodies,
                vec![json!({
                    "url": format!("{}/{}", st.base_url, APPROVED_ORGANIZATION),
                    "runner_event": "register"
                })]
            );
            assert_eq!(
                st.session_refreshes, 1,
                "401 on acquirejobs must refresh session"
            );
            assert!(st.long_poll_max_capacities.iter().all(|c| c == "1"));
            assert_eq!(st.acquired_jobs, vec![(100, RUNNER_REQUEST_ID)]);
            assert_eq!(st.jit_configs_minted, 1);
            assert!(st.deleted_messages.contains(&1));
            assert!(st.all_owned_sessions_deleted());
            assert!(st.all_created_scale_sets_deleted());
        }

        // Verify sealed wire order: plaintext JIT config never travelled unsealed on NATS.
        let agent = s.bus.agent().unwrap();
        let wire_orders = agent.wire_orders();
        assert_eq!(wire_orders.len(), 1);
        assert_eq!(wire_orders[0].node, TEST_NODE);
        assert_eq!(wire_orders[0].order.kind, action::CI_SCALESET_RUN);
        assert!(!wire_orders[0].order.sealed.is_empty());
        assert_no_canaries(
            "wire order JSON",
            &serde_json::to_string(&wire_orders[0].order).unwrap(),
        );

        // Verify Incus ACL, profile, unprivileged container bounds, four identity markers,
        // private stdin handoff, and verified post-run deletion.
        let acl = fake_incus
            .doc("/1.0/network-acls/orbit-ci?project=default")
            .expect("orbit-ci ACL present");
        assert_eq!(acl["config"][OWNER_KEY], OWNER_VALUE);
        assert_eq!(acl["egress"].as_array().unwrap().len(), 1);
        assert_eq!(acl["egress"][0]["destination"], "10.253.0.1/32");
        assert_eq!(acl["egress"][0]["destination_port"], "3128");
        assert_eq!(acl["ingress"].as_array().unwrap().len(), 0);

        let profile = fake_incus
            .doc("/1.0/profiles/orbit-ci?project=orbit-instances")
            .expect("orbit-ci profile present");
        assert_eq!(profile["config"][OWNER_KEY], OWNER_VALUE);
        assert_eq!(profile["config"]["security.privileged"], "false");
        assert_eq!(profile["config"]["security.nesting"], "false");
        assert_eq!(profile["devices"].as_object().unwrap().len(), 2);

        let container_name = result["runner"]["container_name"].as_str().unwrap();
        let incus_calls = fake_incus.calls();
        for c in &incus_calls {
            assert_no_canaries(
                &format!("Incus {} {}", c.method, c.target),
                &serde_json::to_string(&c.body).unwrap(),
            );
        }
        let create = incus_calls
            .iter()
            .find(|c| c.method == "POST" && c.target == "/1.0/instances?project=orbit-instances")
            .expect("container created");
        assert_eq!(create.body["profiles"], json!(["orbit-ci"]));
        assert_eq!(create.body["config"]["security.privileged"], "false");
        assert_eq!(create.body["config"]["security.nesting"], "false");
        assert_eq!(create.body["config"]["security.idmap.isolated"], "true");
        assert_eq!(create.body["config"][OWNER_KEY], OWNER_VALUE);
        assert_eq!(create.body["config"][FINGERPRINT_KEY], IMAGE_FP);
        assert!(create.body["config"][RUN_ID_KEY].is_string());

        let exec_call = incus_calls
            .iter()
            .find(|c| {
                c.method == "POST"
                    && c.target
                        == format!("/1.0/instances/{container_name}/exec?project=orbit-instances")
                    && c.body["command"] == json!([BOOTSTRAP_PATH])
            })
            .expect("bootstrap exec recorded");
        assert_eq!(exec_call.body["user"], RUNNER_UID);
        assert_eq!(exec_call.body["group"], RUNNER_GID);
        assert_eq!(exec_call.body["cwd"], RUNNER_WORKDIR);

        let stdins = fake_incus.exec_stdins();
        let (_, _, stdin_bytes) = stdins
            .iter()
            .find(|(inst, argv, _)| inst == container_name && argv == &[BOOTSTRAP_PATH.to_owned()])
            .expect("private stdin handoff recorded");
        assert_eq!(
            String::from_utf8_lossy(stdin_bytes),
            format!("{CANARY_JIT_CONFIG}\n")
        );
        assert!(
            fake_incus
                .doc(&format!(
                    "/1.0/instances/{container_name}?project=orbit-instances"
                ))
                .is_none(),
            "disposable container must be absent after run"
        );

        // Zero secrets in SQLite operations, ci_scaleset_proofs, or captured tracing logs.
        assert_operations_hold_none_of(&all_canaries()).await;
        assert_scaleset_table_holds_no_canaries().await;
        let captured = {
            let guard = log_buf.lock().unwrap();
            String::from_utf8_lossy(&guard[log_start..]).into_owned()
        };
        assert_no_canaries("captured tracing logs", &captured);
    })
    .await;
}

#[tokio::test]
async fn hub_restart_recovery_reconciles_owned_resources_without_replay_and_quarantines_ambiguous_states()
 {
    // 1. Interrupted after SessionCreated (before order dispatch):
    //    `operations::resume` cleans ONLY owned session + owned Scale Set, leaves foreign Scale
    //    Set & foreign runner untouched, does NOT replay, marks `cleaned`, and unblocks admission.
    {
        let gh = SyntheticGitHub::start();
        let owned_ss_id = 100;
        let foreign_ss_id = 55;
        let owned_session_id = Uuid::new_v4().to_string();
        {
            let mut st = gh.state.lock().unwrap();
            st.scale_sets.insert(
                foreign_ss_id,
                MockScaleSet {
                    id: foreign_ss_id,
                    name: "sabre-existing-prod-set".into(),
                    runner_group_id: 1,
                    deleted: false,
                },
            );
            st.scale_sets.insert(
                owned_ss_id,
                MockScaleSet {
                    id: owned_ss_id,
                    name: SCALE_SET_NAME.into(),
                    runner_group_id: 1,
                    deleted: false,
                },
            );
            st.sessions.insert(
                owned_session_id.clone(),
                MockSession {
                    scale_set_id: owned_ss_id,
                    owner_name: "orbit-hub-proof-interrupted-1".into(),
                    active_token: CANARY_QUEUE_TOKEN.into(),
                    deleted: false,
                },
            );
            st.runners.insert(
                901,
                MockRunner {
                    id: 901,
                    name: "sabre-foreign-runner".into(),
                    scale_set_id: foreign_ss_id,
                    deleted: false,
                },
            );
        }
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;

            // Simulate a running ci.scaleset_proof interrupted after SessionCreated.
            let now = Utc::now();
            let op = crate::operations::record(
                TEST_NODE,
                orbit_hub_core::operations::kinds::CI_SCALESET_PROOF,
                json!({"node": TEST_NODE, "run_id": "proof-interrupted-1"}),
            )
            .await
            .unwrap();
            sdb::insert(
                &NewProofRecord {
                    operation_id: op.id,
                    run_id: "proof-interrupted-1",
                    node: TEST_NODE,
                    organization: APPROVED_ORGANIZATION,
                    installation_id: APPROVED_INSTALLATION_ID,
                    repository: APPROVED_REPOSITORY,
                    repository_id: APPROVED_REPOSITORY_ID,
                    scale_set_name: SCALE_SET_NAME,
                    runner_group_id: 1,
                    owner_name: "orbit-hub-proof-interrupted-1",
                    image_alias: IMAGE_ALIAS,
                    image_fingerprint: IMAGE_FP,
                },
                now,
            )
            .await
            .unwrap();
            sdb::record_scale_set_id(op.id, owned_ss_id, now)
                .await
                .unwrap();
            sdb::record_session_id(op.id, &owned_session_id, now)
                .await
                .unwrap();

            // Simulate Hub restart recovery.
            crate::operations::resume(&s).await.unwrap();

            let settled = finished(&s, &op.id.to_string()).await;
            assert_eq!(settled["status"], "failed", "{settled}");
            assert_eq!(settled["error_code"], "scaleset.interrupted_recovered");

            let rec = sdb::get(op.id).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Cleaned);
            assert!(rec.hub_cleanup_verified);
            assert!(rec.agent_cleanup_verified);

            {
                let st = gh.state.lock().unwrap();
                assert_eq!(
                    st.jit_configs_minted, 0,
                    "restart recovery must NEVER replay"
                );
                assert!(
                    s.bus.agent().unwrap().runs().is_empty(),
                    "must NEVER dispatch order"
                );
                assert!(st.sessions[&owned_session_id].deleted);
                assert!(st.scale_sets[&owned_ss_id].deleted);
                assert!(
                    !st.scale_sets[&foreign_ss_id].deleted,
                    "foreign Scale Set untouched"
                );
                assert!(!st.runners[&901].deleted, "foreign runner untouched");
            }
            assert_scaleset_table_holds_no_canaries().await;
        })
        .await;
    }

    // 2. Interrupted during CreatingScaleSet (no confirmed scale_set_id) while a Scale Set with
    //    that name exists on GitHub -> AMBIGUOUS! Must NEVER delete it, MUST quarantine, and
    //    block subsequent proofs across restarts with `409 ci.scaleset_quarantined`.
    {
        let gh = SyntheticGitHub::start();
        gh.state.lock().unwrap().scale_sets.insert(
            77,
            MockScaleSet {
                id: 77,
                name: SCALE_SET_NAME.into(),
                runner_group_id: 1,
                deleted: false,
            },
        );
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;

            let now = Utc::now();
            let op = crate::operations::record(
                TEST_NODE,
                orbit_hub_core::operations::kinds::CI_SCALESET_PROOF,
                json!({"node": TEST_NODE, "run_id": "proof-ambiguous-create"}),
            )
            .await
            .unwrap();
            sdb::insert(
                &NewProofRecord {
                    operation_id: op.id,
                    run_id: "proof-ambiguous-create",
                    node: TEST_NODE,
                    organization: APPROVED_ORGANIZATION,
                    installation_id: APPROVED_INSTALLATION_ID,
                    repository: APPROVED_REPOSITORY,
                    repository_id: APPROVED_REPOSITORY_ID,
                    scale_set_name: SCALE_SET_NAME,
                    runner_group_id: 1,
                    owner_name: "orbit-hub-proof-ambiguous-create",
                    image_alias: IMAGE_ALIAS,
                    image_fingerprint: IMAGE_FP,
                },
                now,
            )
            .await
            .unwrap();
            sdb::set_phase(op.id, Phase::CreatingScaleSet, now)
                .await
                .unwrap();

            crate::operations::resume(&s).await.unwrap();

            let settled = finished(&s, &op.id.to_string()).await;
            assert_eq!(settled["status"], "failed", "{settled}");
            assert_eq!(settled["error_code"], "scaleset.quarantined");
            assert!(
                !gh.state.lock().unwrap().scale_sets[&77].deleted,
                "unconfirmed Scale Set must NEVER be deleted"
            );

            // Quarantine blocks subsequent proofs even after restart!
            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{reply}");
            assert_eq!(reply["error"]["code"], "ci.scaleset_quarantined");
        })
        .await;
    }

    // 3. Interrupted during DispatchingOrder (Orbit Agent cleanup unverified!):
    //    Hub cleans owned GitHub resources (session, runner, Scale Set), leaves foreign resources
    //    untouched, NEVER replays `ci.scaleset_run`, quarantines because Orbit Agent cleanup is
    //    unverified, and blocks new proofs across restarts!
    {
        let gh = SyntheticGitHub::start();
        let owned_ss_id = 101;
        let owned_session_id = Uuid::new_v4().to_string();
        let owned_runner_id = 505;
        let foreign_runner_id = 999;
        {
            let mut st = gh.state.lock().unwrap();
            st.scale_sets.insert(
                owned_ss_id,
                MockScaleSet {
                    id: owned_ss_id,
                    name: SCALE_SET_NAME.into(),
                    runner_group_id: 1,
                    deleted: false,
                },
            );
            st.sessions.insert(
                owned_session_id.clone(),
                MockSession {
                    scale_set_id: owned_ss_id,
                    owner_name: "orbit-hub-proof-inflight".into(),
                    active_token: CANARY_QUEUE_TOKEN.into(),
                    deleted: false,
                },
            );
            st.runners.insert(
                owned_runner_id,
                MockRunner {
                    id: owned_runner_id,
                    name: "orbit-ci-runner-inflight".into(),
                    scale_set_id: owned_ss_id,
                    deleted: false,
                },
            );
            st.runners.insert(
                foreign_runner_id,
                MockRunner {
                    id: foreign_runner_id,
                    name: "sabre-prod-runner".into(),
                    scale_set_id: 12,
                    deleted: false,
                },
            );
        }
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;

            let now = Utc::now();
            let op = crate::operations::record(
                TEST_NODE,
                orbit_hub_core::operations::kinds::CI_SCALESET_PROOF,
                json!({"node": TEST_NODE, "run_id": "proof-inflight"}),
            )
            .await
            .unwrap();
            sdb::insert(
                &NewProofRecord {
                    operation_id: op.id,
                    run_id: "proof-inflight",
                    node: TEST_NODE,
                    organization: APPROVED_ORGANIZATION,
                    installation_id: APPROVED_INSTALLATION_ID,
                    repository: APPROVED_REPOSITORY,
                    repository_id: APPROVED_REPOSITORY_ID,
                    scale_set_name: SCALE_SET_NAME,
                    runner_group_id: 1,
                    owner_name: "orbit-hub-proof-inflight",
                    image_alias: IMAGE_ALIAS,
                    image_fingerprint: IMAGE_FP,
                },
                now,
            )
            .await
            .unwrap();
            sdb::record_scale_set_id(op.id, owned_ss_id, now)
                .await
                .unwrap();
            sdb::record_session_id(op.id, &owned_session_id, now)
                .await
                .unwrap();
            sdb::record_generating_jit(op.id, "orbit-ci-runner-inflight", "orbit-ci-inflight", now)
                .await
                .unwrap();
            sdb::record_dispatching_order(
                op.id,
                owned_runner_id,
                &format!("{}.ci.scaleset-run.run", op.id),
                now,
            )
            .await
            .unwrap();

            crate::operations::resume(&s).await.unwrap();

            let settled = finished(&s, &op.id.to_string()).await;
            assert_eq!(settled["status"], "failed", "{settled}");
            assert_eq!(settled["error_code"], "scaleset.quarantined");

            let rec = sdb::get(op.id).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Quarantined);
            assert!(
                rec.hub_cleanup_verified,
                "Hub resources were verified deleted"
            );
            assert!(
                !rec.agent_cleanup_verified,
                "Orbit Agent cleanup stays unverified"
            );

            {
                let st = gh.state.lock().unwrap();
                assert!(st.sessions[&owned_session_id].deleted);
                assert!(st.runners[&owned_runner_id].deleted);
                assert!(st.scale_sets[&owned_ss_id].deleted);
                assert!(
                    !st.runners[&foreign_runner_id].deleted,
                    "foreign runner untouched"
                );
                assert!(
                    s.bus.agent().unwrap().runs().is_empty(),
                    "must never replay order"
                );
            }

            // Second restart STILL preserves quarantine and blocks admission!
            crate::operations::resume(&s).await.unwrap();
            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{reply}");
            assert_eq!(reply["error"]["code"], "ci.scaleset_quarantined");
            assert_scaleset_table_holds_no_canaries().await;
        })
        .await;
    }
}

#[tokio::test]
async fn teardown_failure_quarantines_and_blocks_new_proofs_across_restarts() {
    let gh = SyntheticGitHub::start();
    {
        let mut st = gh.state.lock().unwrap();
        st.fail_delete_scale_set = true;
        st.enqueue_message(job_available_message(1, SCALE_SET_NAME));
    }
    let (_fake, _tmp, target) = setup_fake_incus(0);
    let app = build_app(&gh, target, true);

    app.scope(async || {
        let s = state(&app).await;
        seed_fleet_and_app(&s, true).await;

        let (status, reply) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/proof",
            Some(valid_proof_body()),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let op_id = reply["data"]["id"].as_str().unwrap();
        let op = finished(&s, op_id).await;
        assert_eq!(op["status"], "failed", "{op}");
        assert_eq!(op["error_code"], "scaleset.quarantined");

        let rec = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
        assert_eq!(rec.phase, Phase::Quarantined);
        assert!(!rec.hub_cleanup_verified);
        assert!(rec.agent_cleanup_verified);

        let (blocked_status, blocked_body) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/proof",
            Some(valid_proof_body()),
        )
        .await;
        assert_eq!(blocked_status, StatusCode::CONFLICT, "{blocked_body}");
        assert_eq!(blocked_body["error"]["code"], "ci.scaleset_quarantined");
        assert_operations_hold_none_of(&all_canaries()).await;
        assert_scaleset_table_holds_no_canaries().await;
    })
    .await;
}

#[tokio::test]
async fn auth_negative_controls_fail_closed_and_expose_no_token_or_jwt_endpoints() {
    // 1. Missing GitHub App -> 409 github.app_missing and no raw JWT/admin/token endpoints exist.
    {
        let gh = SyntheticGitHub::start();
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, false).await;

            let (status, body) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(body["error"]["code"], "github.app_missing");
            assert_eq!(operation_count().await, 0);

            for forbidden in [
                "/api/v1/github/jwt",
                "/api/v1/ci/scaleset/token",
                "/api/v1/ci/scaleset/admin-token",
            ] {
                let (st, _) = call(&s, Method::GET, forbidden, None).await;
                assert_eq!(st, StatusCode::NOT_FOUND, "{forbidden}");
            }
        })
        .await;
    }

    // 2. Wrong installation ID, suspended installation, missing runner-write permission,
    //    over-broad minted org token permissions, expired admin JWT, and SSRF URLs all fail closed.
    type Mutator = Box<dyn Fn(&mut MockGitHubState)>;
    let cases: Vec<(&str, Mutator, &str)> = vec![
        (
            "wrong_installation_id",
            Box::new(|st| st.installation_id = 999_999),
            "scaleset.not_authorized",
        ),
        (
            "suspended_installation",
            Box::new(|st| st.installation_suspended = true),
            "scaleset.not_authorized",
        ),
        (
            "missing_org_runner_write",
            Box::new(|st| st.installation_permissions = json!({"actions": "read"})),
            "scaleset.not_authorized",
        ),
        (
            "overbroad_minted_org_token",
            Box::new(|st| {
                st.org_token_override_permissions = Some(json!({
                    "organization_self_hosted_runners": "write",
                    "contents": "write"
                }));
            }),
            "scaleset.not_authorized",
        ),
        (
            "expired_admin_jwt",
            Box::new(|st| {
                st.admin_jwt = make_admin_jwt(-600);
            }),
            "scaleset.not_authorized",
        ),
        (
            "ssrf_untrusted_actions_url",
            Box::new(|st| {
                st.override_actions_url = Some("http://169.254.169.254/latest/meta-data".into());
            }),
            "scaleset.upstream_unavailable",
        ),
        (
            "ssrf_untrusted_queue_url",
            Box::new(|st| {
                st.override_queue_url = Some("http://169.254.169.254/queue".into());
            }),
            "scaleset.upstream_unavailable",
        ),
    ];

    for (label, mutate, expected_code) in cases {
        let gh = SyntheticGitHub::start();
        mutate(&mut gh.state.lock().unwrap());
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;

            let (status, body) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{label}: {body}");
            let op_id = body["data"]["id"].as_str().unwrap();
            let op = finished(&s, op_id).await;
            assert_eq!(op["status"], "failed", "{label}: {op}");
            assert_eq!(op["error_code"], expected_code, "{label}: {op}");
            assert_no_canaries(label, &op.to_string());
            assert_operations_hold_none_of(&all_canaries()).await;
            assert_scaleset_table_holds_no_canaries().await;

            let st = gh.state.lock().unwrap();
            assert_eq!(st.jit_configs_minted, 0, "{label}: zero JIT mints");
            assert!(
                s.bus.agent().unwrap().runs().is_empty(),
                "{label}: zero Orbit Agent orders"
            );
            assert!(
                st.all_created_scale_sets_deleted(),
                "{label}: any created Scale Set must be torn down"
            );
        })
        .await;
    }
}

#[tokio::test]
async fn validation_and_approval_pinning_rejects_unapproved_targets_and_bounds() {
    let gh = SyntheticGitHub::start();
    let (_fake, _tmp, target) = setup_fake_incus(0);
    let app = build_app(&gh, target, false);

    app.scope(async || {
        let s = state(&app).await;
        seed_fleet_and_app(&s, true).await;

        type BodyMutator = Box<dyn Fn(&mut Value)>;
        let mutations: Vec<(&str, BodyMutator)> = vec![
            (
                "wrong_org",
                Box::new(|b| b["organization"] = json!("other-org")),
            ),
            (
                "wrong_installation",
                Box::new(|b| b["installation_id"] = json!(12345)),
            ),
            (
                "wrong_repo",
                Box::new(|b| b["repository"] = json!("hardimpactdev/other")),
            ),
            (
                "wrong_repo_id",
                Box::new(|b| b["repository_id"] = json!(42)),
            ),
            (
                "bad_scale_set_prefix",
                Box::new(|b| b["scale_set_name"] = json!("prod-runner-set")),
            ),
            (
                "bad_workflow_traversal",
                Box::new(|b| b["workflow_path"] = json!(".github/workflows/../evil.yml")),
            ),
            (
                "bad_head_sha",
                Box::new(|b| b["head_sha"] = json!("not-a-sha")),
            ),
            (
                "bad_image_fp",
                Box::new(|b| b["image_fingerprint"] = json!("deadbeef")),
            ),
            (
                "excessive_cpu",
                Box::new(|b| b["limits"] = json!({"cpu": 64})),
            ),
        ];

        for (label, mutate) in mutations {
            let mut body = valid_proof_body();
            mutate(&mut body);
            let (status, reply) =
                call(&s, Method::POST, "/api/v1/ci/scaleset/proof", Some(body)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{label}: {reply}");
            assert_eq!(reply["error"]["code"], "validation.failed", "{label}");
        }
        assert_eq!(operation_count().await, 0);
        assert_eq!(gh.state.lock().unwrap().org_token_requests.len(), 0);
    })
    .await;
}

#[tokio::test]
async fn correlation_negative_controls_fail_closed_with_zero_jit_and_verified_teardown() {
    type Setup = Box<dyn Fn(&mut MockGitHubState)>;
    let cases: Vec<(&str, Setup)> = vec![
        (
            "wrong_repo_id_in_rest_run",
            Box::new(|st| {
                st.run_response["repository"]["id"] = json!(999_999);
                st.enqueue_message(job_available_message(1, SCALE_SET_NAME));
            }),
        ),
        (
            "fork_head_repository",
            Box::new(|st| {
                st.run_response["head_repository"]["id"] = json!(888_888);
                st.enqueue_message(job_available_message(1, SCALE_SET_NAME));
            }),
        ),
        (
            "wrong_workflow_path",
            Box::new(|st| {
                st.run_response["path"] = json!(".github/workflows/other.yml");
                st.enqueue_message(job_available_message(1, SCALE_SET_NAME));
            }),
        ),
        (
            "wrong_head_sha",
            Box::new(|st| {
                st.run_response["head_sha"] = json!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
                st.enqueue_message(job_available_message(1, SCALE_SET_NAME));
            }),
        ),
        (
            "wrong_job_name",
            Box::new(|st| {
                st.jobs_response["jobs"][0]["name"] = json!("different-job");
                st.enqueue_message(job_available_message(1, SCALE_SET_NAME));
            }),
        ),
        (
            "ambiguous_duplicate_jobs",
            Box::new(|st| {
                st.jobs_response = json!({
                    "total_count": 2,
                    "jobs": [
                        {
                            "id": JOB_ID,
                            "run_id": WORKFLOW_RUN_ID,
                            "run_attempt": RUN_ATTEMPT,
                            "head_sha": HEAD_SHA,
                            "name": JOB_NAME,
                            "status": "queued",
                            "labels": [SCALE_SET_NAME]
                        },
                        {
                            "id": JOB_ID + 1,
                            "run_id": WORKFLOW_RUN_ID,
                            "run_attempt": RUN_ATTEMPT,
                            "head_sha": HEAD_SHA,
                            "name": JOB_NAME,
                            "status": "queued",
                            "labels": [SCALE_SET_NAME]
                        }
                    ]
                });
                st.enqueue_message(job_available_message(1, SCALE_SET_NAME));
            }),
        ),
        (
            "foreign_job_in_scaleset_message",
            Box::new(|st| {
                let foreign = json!([{
                    "messageType": "JobAvailable",
                    "runnerRequestId": 99999,
                    "ownerName": APPROVED_ORGANIZATION,
                    "repositoryName": "some-other-repo",
                    "workflowRunId": 12345,
                    "jobWorkflowRef": "hardimpactdev/some-other-repo/.github/workflows/ci.yml@refs/heads/main",
                    "jobDisplayName": "build",
                    "requestLabels": [SCALE_SET_NAME]
                }])
                .to_string();
                st.enqueue_message(json!({
                    "messageId": 1,
                    "messageType": "RunnerScaleSetJobMessages",
                    "body": foreign
                }));
            }),
        ),
    ];

    for (label, setup) in cases {
        let gh = SyntheticGitHub::start();
        setup(&mut gh.state.lock().unwrap());
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);

        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;

            let mut body = valid_proof_body();
            if label == "ambiguous_duplicate_jobs" {
                body.as_object_mut().unwrap().remove("job_id");
            }
            let (status, reply) =
                call(&s, Method::POST, "/api/v1/ci/scaleset/proof", Some(body)).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{label}: {reply}");
            let op_id = reply["data"]["id"].as_str().unwrap();
            let op = finished(&s, op_id).await;
            assert_eq!(op["status"], "failed", "{label}: {op}");
            let expected_code = if label == "ambiguous_duplicate_jobs" {
                "scaleset.ambiguous_job"
            } else {
                "scaleset.correlation_mismatch"
            };
            assert_eq!(op["error_code"], expected_code, "{label}: {op}");

            let st = gh.state.lock().unwrap();
            assert_eq!(st.jit_configs_minted, 0, "{label}: zero JIT mints");
            assert!(
                s.bus.agent().unwrap().runs().is_empty(),
                "{label}: zero Orbit Agent orders"
            );
            assert!(
                st.all_owned_sessions_deleted(),
                "{label}: session must be torn down"
            );
            assert!(
                st.all_created_scale_sets_deleted(),
                "{label}: Scale Set must be torn down"
            );
        })
        .await;
    }
}

#[tokio::test]
async fn deduplication_max_one_idempotency_and_existing_resource_protection() {
    // 1. Duplicate JobAvailable + JobAssigned for the same runnerRequestId -> deduplicated to 1 JIT
    //    mint and 1 Orbit Agent run.
    {
        let gh = SyntheticGitHub::start();
        let dup_body = json!([
            {
                "messageType": "JobAvailable",
                "runnerRequestId": RUNNER_REQUEST_ID,
                "ownerName": APPROVED_ORGANIZATION,
                "repositoryName": "orbit",
                "workflowRunId": WORKFLOW_RUN_ID,
                "jobWorkflowRef": format!("{APPROVED_REPOSITORY}/{WORKFLOW_PATH}@{GIT_REF}"),
                "jobDisplayName": JOB_NAME,
                "requestLabels": [SCALE_SET_NAME]
            },
            {
                "messageType": "JobAssigned",
                "runnerRequestId": RUNNER_REQUEST_ID,
                "ownerName": APPROVED_ORGANIZATION,
                "repositoryName": "orbit",
                "workflowRunId": WORKFLOW_RUN_ID,
                "jobWorkflowRef": format!("{APPROVED_REPOSITORY}/{WORKFLOW_PATH}@{GIT_REF}"),
                "jobDisplayName": JOB_NAME,
                "requestLabels": [SCALE_SET_NAME]
            }
        ])
        .to_string();
        gh.state.lock().unwrap().enqueue_message(json!({
            "messageId": 1,
            "messageType": "RunnerScaleSetJobMessages",
            "body": dup_body
        }));
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, true);
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;
            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED);
            let op = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
            assert_eq!(op["status"], "succeeded", "{op}");
            let st = gh.state.lock().unwrap();
            assert_eq!(
                st.jit_configs_minted, 1,
                "deduplicated to a single JIT mint"
            );
            assert_eq!(s.bus.agent().unwrap().runs().len(), 1);
            assert!(st.all_owned_sessions_deleted());
            assert!(st.all_created_scale_sets_deleted());
        })
        .await;
    }

    // 2. Two distinct jobs in one message -> fails closed (`scaleset.unexpected_job`), 0 JIT mints.
    {
        let gh = SyntheticGitHub::start();
        let multi_body = json!([
            {
                "messageType": "JobAvailable",
                "runnerRequestId": RUNNER_REQUEST_ID,
                "ownerName": APPROVED_ORGANIZATION,
                "repositoryName": "orbit",
                "workflowRunId": WORKFLOW_RUN_ID,
                "jobWorkflowRef": format!("{APPROVED_REPOSITORY}/{WORKFLOW_PATH}@{GIT_REF}"),
                "jobDisplayName": JOB_NAME,
                "requestLabels": [SCALE_SET_NAME]
            },
            {
                "messageType": "JobAvailable",
                "runnerRequestId": RUNNER_REQUEST_ID + 1,
                "ownerName": APPROVED_ORGANIZATION,
                "repositoryName": "orbit",
                "workflowRunId": WORKFLOW_RUN_ID,
                "jobWorkflowRef": format!("{APPROVED_REPOSITORY}/{WORKFLOW_PATH}@{GIT_REF}"),
                "jobDisplayName": JOB_NAME,
                "requestLabels": [SCALE_SET_NAME]
            }
        ])
        .to_string();
        gh.state.lock().unwrap().enqueue_message(json!({
            "messageId": 1,
            "messageType": "RunnerScaleSetJobMessages",
            "body": multi_body
        }));
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;
            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED);
            let op = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
            assert_eq!(op["status"], "failed", "{op}");
            assert_eq!(op["error_code"], "scaleset.unexpected_job");
            let st = gh.state.lock().unwrap();
            assert_eq!(st.jit_configs_minted, 0);
            assert!(st.all_owned_sessions_deleted());
            assert!(st.all_created_scale_sets_deleted());
        })
        .await;
    }

    // 3. Pre-existing Scale Set with the same name -> refused (`scaleset.already_exists`),
    //    existing Scale Set untouched and never deleted.
    {
        let gh = SyntheticGitHub::start();
        gh.state.lock().unwrap().scale_sets.insert(
            7,
            MockScaleSet {
                id: 7,
                name: SCALE_SET_NAME.to_owned(),
                runner_group_id: 1,
                deleted: false,
            },
        );
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;
            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED);
            let op = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
            assert_eq!(op["status"], "failed", "{op}");
            assert_eq!(op["error_code"], "scaleset.already_exists");
            let st = gh.state.lock().unwrap();
            assert!(
                !st.scale_sets[&7].deleted,
                "pre-existing Scale Set must never be deleted"
            );
            assert_eq!(st.jit_configs_minted, 0);
        })
        .await;
    }

    // 4. Max-1 concurrent lock (`409 ci.scaleset_busy`) AND `Idempotency-Key` replay / conflict.
    {
        let gh = SyntheticGitHub::start();
        let session_created = Arc::clone(&gh.state.lock().unwrap().session_created);
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, true);
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;

            let body = valid_proof_body();
            let res1 = s
                .app
                .post("/api/v1/ci/scaleset/proof")
                .header("Idempotency-Key", "proof-idem-key-1")
                .json(body.clone())
                .await;
            assert_eq!(res1.status(), StatusCode::ACCEPTED, "{}", res1.text());
            let body1: Value = serde_json::from_str(&res1.text()).unwrap();
            let op_id = body1["data"]["id"].as_str().unwrap().to_owned();

            tokio::time::timeout(Duration::from_secs(5), session_created.notified())
                .await
                .expect("session created");

            // Replay with the SAME Idempotency-Key and SAME body returns the original 202 op ID.
            let replay = s
                .app
                .post("/api/v1/ci/scaleset/proof")
                .header("Idempotency-Key", "proof-idem-key-1")
                .json(body.clone())
                .await;
            assert_eq!(replay.status(), StatusCode::ACCEPTED, "{}", replay.text());
            let replay_body: Value = serde_json::from_str(&replay.text()).unwrap();
            assert_eq!(replay_body["data"]["id"], op_id);

            // Same Idempotency-Key with DIFFERENT body -> 409 operation.idempotency_conflict.
            let mut altered = body.clone();
            altered["scale_set_name"] = json!("orbit-ci-proof-set-other");
            let conflict = s
                .app
                .post("/api/v1/ci/scaleset/proof")
                .header("Idempotency-Key", "proof-idem-key-1")
                .json(altered)
                .await;
            assert_eq!(
                conflict.status(),
                StatusCode::CONFLICT,
                "{}",
                conflict.text()
            );
            let conflict_body: Value = serde_json::from_str(&conflict.text()).unwrap();
            assert_eq!(
                conflict_body["error"]["code"],
                "operation.idempotency_conflict"
            );

            // Concurrent second request without that key -> 409 ci.scaleset_busy (Max 1!).
            let (busy_status, busy_body) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(busy_status, StatusCode::CONFLICT, "{busy_body}");
            assert_eq!(busy_body["error"]["code"], "ci.scaleset_busy");

            // Deliver the approved job so the first proof completes and tears down cleanly.
            gh.state
                .lock()
                .unwrap()
                .enqueue_message(job_available_message(1, SCALE_SET_NAME));
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "succeeded", "{op}");
        })
        .await;
    }
}

#[tokio::test]
async fn wait_timeout_cancellation_and_runner_failure_clean_up_all_resources() {
    // 1. Bounded wait timeout -> fails `scaleset.wait_timeout`, 0 JIT mints, verified teardown.
    {
        let gh = SyntheticGitHub::start();
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;
            let mut body = valid_proof_body();
            body["wait_timeout_seconds"] = json!(1);

            let (status, reply) =
                call(&s, Method::POST, "/api/v1/ci/scaleset/proof", Some(body)).await;
            assert_eq!(status, StatusCode::ACCEPTED);
            let op = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
            assert_eq!(op["status"], "failed", "{op}");
            assert_eq!(op["error_code"], "scaleset.wait_timeout");

            let st = gh.state.lock().unwrap();
            assert_eq!(st.jit_configs_minted, 0);
            assert!(st.all_owned_sessions_deleted());
            assert!(st.all_created_scale_sets_deleted());
        })
        .await;
    }

    // 2. Operation cancellation during wait -> cancelled, session + Scale Set torn down cleanly.
    {
        let gh = SyntheticGitHub::start();
        let session_created = Arc::clone(&gh.state.lock().unwrap().session_created);
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED);
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();

            tokio::time::timeout(Duration::from_secs(5), session_created.notified())
                .await
                .expect("session created");

            let (cancel_status, cancel_body) = call(
                &s,
                Method::POST,
                &format!("/api/v1/operations/{op_id}/cancel"),
                None,
            )
            .await;
            assert_eq!(cancel_status, StatusCode::ACCEPTED, "{cancel_body}");

            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "cancelled", "{op}");

            let st = gh.state.lock().unwrap();
            assert_eq!(st.jit_configs_minted, 0);
            assert!(st.all_owned_sessions_deleted());
            assert!(st.all_created_scale_sets_deleted());
        })
        .await;
    }

    // 3. Runner nonzero exit -> fails `ci.runner_nonzero_exit`, Incus container verified deleted,
    //    ephemeral Actions runner removed via `/_apis/distributedtask/pools/0/agents/{id}`,
    //    session + Scale Set torn down.
    {
        let gh = SyntheticGitHub::start();
        gh.state
            .lock()
            .unwrap()
            .enqueue_message(job_available_message(1, SCALE_SET_NAME));
        let (fake_incus, _tmp, target) = setup_fake_incus(1);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED);
            let op = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
            assert_eq!(op["status"], "failed", "{op}");
            assert_eq!(op["error_code"], "ci.runner_nonzero_exit");
            assert_no_canaries("nonzero exit operation", &op.to_string());
            assert_operations_hold_none_of(&all_canaries()).await;
            assert_scaleset_table_holds_no_canaries().await;

            // Ephemeral Actions runner removed via Actions Service endpoint because JobCompleted
            // did not arrive.
            let st = gh.state.lock().unwrap();
            assert_eq!(st.jit_configs_minted, 1);
            assert_eq!(st.removed_runners, vec![500]);
            assert!(st.all_owned_sessions_deleted());
            assert!(st.all_created_scale_sets_deleted());

            // Container created by Orbit Agent was deleted and is absent.
            let create = fake_incus
                .calls()
                .into_iter()
                .find(|c| {
                    c.method == "POST" && c.target == "/1.0/instances?project=orbit-instances"
                })
                .expect("container was created");
            let name = create.body["name"].as_str().unwrap();
            assert!(
                fake_incus
                    .doc(&format!("/1.0/instances/{name}?project=orbit-instances"))
                    .is_none(),
                "failed run container must be deleted"
            );
        })
        .await;
    }
}

#[tokio::test]
async fn verified_cleanup_on_start_failure_and_timeout_preserves_failure_and_admits_next_proof() {
    // 1. Container start failure after creation + verified cleanup -> preserves
    //    `ci.runner_start_failed`, marks proof `Cleaned`, and admits + succeeds on the next proof.
    {
        let gh = SyntheticGitHub::start();
        gh.state
            .lock()
            .unwrap()
            .enqueue_message(job_available_message(1, SCALE_SET_NAME));
        let (fake_incus, _tmp, target) = setup_fake_incus(0);
        fake_incus.fail_next_start("simulated start failure");
        let app = build_app(&gh, target.clone(), true);
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let first_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let first_op = finished(&s, &first_id).await;
            assert_eq!(first_op["status"], "failed", "{first_op}");
            assert_eq!(first_op["error_code"], "ci.runner_start_failed");

            let rec = sdb::get(first_id.parse().unwrap()).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Cleaned);
            assert!(rec.hub_cleanup_verified);
            assert!(rec.agent_cleanup_verified);
            assert_eq!(std::fs::read_dir(&target.state_dir).unwrap().count(), 0);
            let container = rec.container_name.as_deref().unwrap();
            assert!(
                fake_incus
                    .doc(&format!(
                        "/1.0/instances/{container}?project=orbit-instances"
                    ))
                    .is_none(),
                "start-failed container must be verified absent"
            );
            {
                let st = gh.state.lock().unwrap();
                assert!(st.all_owned_sessions_deleted());
                assert!(st.all_created_scale_sets_deleted());
                assert_eq!(st.removed_runners, vec![500]);
            }

            // Next proof MUST be admitted and succeed cleanly.
            let next_set = "orbit-ci-proof-after-start-fail";
            {
                let mut st = gh.state.lock().unwrap();
                st.jobs_response["jobs"][0]["labels"] = json!([next_set]);
                st.enqueue_message(job_available_message(2, next_set));
            }
            let mut next_body = valid_proof_body();
            next_body["scale_set_name"] = json!(next_set);
            let (status2, reply2) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(next_body),
            )
            .await;
            assert_eq!(status2, StatusCode::ACCEPTED, "{reply2}");
            let second_op = finished(&s, reply2["data"]["id"].as_str().unwrap()).await;
            assert_eq!(second_op["status"], "succeeded", "{second_op}");
            assert_eq!(second_op["result"]["job_result"], "succeeded");
            assert_eq!(second_op["result"]["teardown_verified"], true);
            assert_operations_hold_none_of(&all_canaries()).await;
            assert_scaleset_table_holds_no_canaries().await;
        })
        .await;
    }

    // 2. Runner execution timeout + verified cleanup -> preserves `ci.runner_timeout`, marks proof
    //    `Cleaned`, and admits + succeeds on the next proof.
    {
        let gh = SyntheticGitHub::start();
        gh.state
            .lock()
            .unwrap()
            .enqueue_message(job_available_message(1, SCALE_SET_NAME));
        let (fake_incus, _tmp, target) = setup_fake_incus(0);
        fake_incus.timeout_next_exec(BOOTSTRAP_PATH);
        let app = build_app(&gh, target.clone(), true);
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;

            let mut timeout_body = valid_proof_body();
            timeout_body["job_timeout_seconds"] = json!(5);
            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(timeout_body),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let first_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let first_op = finished_within(&s, &first_id, Duration::from_secs(12)).await;
            assert_eq!(first_op["status"], "failed", "{first_op}");
            assert_eq!(first_op["error_code"], "ci.runner_timeout");

            let rec = sdb::get(first_id.parse().unwrap()).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Cleaned);
            assert!(rec.hub_cleanup_verified);
            assert!(rec.agent_cleanup_verified);
            assert_eq!(std::fs::read_dir(&target.state_dir).unwrap().count(), 0);
            let container = rec.container_name.as_deref().unwrap();
            assert!(
                fake_incus
                    .doc(&format!(
                        "/1.0/instances/{container}?project=orbit-instances"
                    ))
                    .is_none(),
                "timed-out container must be verified absent"
            );

            // Next proof MUST be admitted and succeed cleanly.
            let next_set = "orbit-ci-proof-after-timeout";
            {
                let mut st = gh.state.lock().unwrap();
                st.jobs_response["jobs"][0]["labels"] = json!([next_set]);
                st.enqueue_message(job_available_message(2, next_set));
            }
            let mut next_body = valid_proof_body();
            next_body["scale_set_name"] = json!(next_set);
            let (status2, reply2) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(next_body),
            )
            .await;
            assert_eq!(status2, StatusCode::ACCEPTED, "{reply2}");
            let second_op = finished(&s, reply2["data"]["id"].as_str().unwrap()).await;
            assert_eq!(second_op["status"], "succeeded", "{second_op}");
            assert_eq!(second_op["result"]["job_result"], "succeeded");
            assert_eq!(second_op["result"]["teardown_verified"], true);
            assert_operations_hold_none_of(&all_canaries()).await;
            assert_scaleset_table_holds_no_canaries().await;
        })
        .await;
    }
}

#[tokio::test]
async fn uncertain_cleanup_mismatched_evidence_or_bare_error_code_quarantines_and_blocks_next_proof()
 {
    // 1. Incomplete teardown on Orbit Agent (delete fails after start error) -> preserves primary
    //    failure, omits CleanupEvidence, quarantines both sides, and blocks next proof.
    {
        let gh = SyntheticGitHub::start();
        gh.state
            .lock()
            .unwrap()
            .enqueue_message(job_available_message(1, SCALE_SET_NAME));
        let (fake_incus, _tmp, target) = setup_fake_incus(0);
        fake_incus.fail_next_start("simulated start failure");
        fake_incus.fail_instance_deletes();
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "failed", "{op}");
            assert_eq!(op["error_code"], "ci.runner_start_failed");

            let rec = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Quarantined);
            assert!(rec.hub_cleanup_verified);
            assert!(!rec.agent_cleanup_verified);

            let (blocked_status, blocked_body) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(blocked_status, StatusCode::CONFLICT, "{blocked_body}");
            assert_eq!(blocked_body["error"]["code"], "ci.scaleset_quarantined");
        })
        .await;
    }

    // 2. Bare pre-create error code WITHOUT CleanupEvidence -> Hub NEVER infers absence from
    //    error class alone; quarantines and blocks next proof.
    {
        let gh = SyntheticGitHub::start();
        gh.state
            .lock()
            .unwrap()
            .enqueue_message(job_available_message(1, SCALE_SET_NAME));
        let app = build_app_with_receipt(&gh, |_node, kind, _params| {
            assert_eq!(kind, action::CI_SCALESET_RUN);
            ActionResult::failure(
                Uuid::nil(),
                ActionError::coded("ci.runner_image_unverified", "no evidence attached"),
            )
        });
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "failed", "{op}");
            assert_eq!(op["error_code"], "ci.runner_image_unverified");

            let rec = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Quarantined);
            assert!(!rec.agent_cleanup_verified);

            let (blocked_status, blocked_body) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(blocked_status, StatusCode::CONFLICT, "{blocked_body}");
            assert_eq!(blocked_body["error"]["code"], "ci.scaleset_quarantined");
        })
        .await;
    }

    // 3. Mismatched CleanupEvidence assignment binding (wrong container_name) -> rejected;
    //    quarantines and blocks next proof.
    {
        let gh = SyntheticGitHub::start();
        gh.state
            .lock()
            .unwrap()
            .enqueue_message(job_available_message(1, SCALE_SET_NAME));
        let app = build_app_with_receipt(&gh, |_node, kind, params| {
            assert_eq!(kind, action::CI_SCALESET_RUN);
            let req: RunRequest = serde_json::from_value(params.clone()).unwrap();
            let wrong_evidence = CleanupEvidence {
                run_id: req.run_id,
                container_name: "orbit-ci-wrongcontainer".into(),
                runner_name: req.runner_name,
                image_alias: req.image_alias,
                image_fingerprint: req.image_fingerprint,
                cleanup_verified: true,
                disposition: CleanupDisposition::RemovedAndAbsent,
            };
            ActionResult::failure_with_output(
                Uuid::nil(),
                ActionError::coded("ci.runner_timeout", "timed out"),
                serde_json::to_value(wrong_evidence).unwrap(),
            )
        });
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "failed", "{op}");
            assert_eq!(op["error_code"], "ci.runner_timeout");

            let rec = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Quarantined);
            assert!(!rec.agent_cleanup_verified);

            let (blocked_status, blocked_body) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(blocked_status, StatusCode::CONFLICT, "{blocked_body}");
            assert_eq!(blocked_body["error"]["code"], "ci.scaleset_quarantined");
        })
        .await;
    }
}

#[tokio::test]
async fn runner_exit_zero_without_authoritative_successful_completion_fails_closed() {
    // 1. JobCompleted arrives with missing/null conclusion -> fails `scaleset.completion_unverified`.
    {
        let gh = SyntheticGitHub::start();
        gh.state
            .lock()
            .unwrap()
            .enqueue_message(job_available_message(1, SCALE_SET_NAME));
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let gh_state = Arc::clone(&gh.state);
        let app = build_app_with_receipt(&gh, move |_node, kind, params| {
            assert_eq!(kind, action::CI_SCALESET_RUN);
            let req: RunRequest = serde_json::from_value(params.clone()).unwrap();
            let outcome = scaleset_runner::execute(&target, &req, &OutputCancel::default());
            if outcome.is_ok() {
                gh_state
                    .lock()
                    .unwrap()
                    .enqueue_message(job_completed_message_custom(
                        99,
                        RUNNER_REQUEST_ID,
                        None,
                        Some(500),
                        Some(&req.runner_name),
                    ));
            }
            scaleset_runner::to_action_result(Uuid::nil(), outcome)
        });
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "failed", "{op}");
            assert_eq!(op["error_code"], "scaleset.completion_unverified");

            let rec = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Cleaned);
            assert!(rec.hub_cleanup_verified);
            assert!(rec.agent_cleanup_verified);
        })
        .await;
    }

    // 2. JobCompleted arrives with `"failed"` conclusion despite runner exit 0 -> fails
    //    `scaleset.job_not_succeeded`.
    {
        let gh = SyntheticGitHub::start();
        gh.state
            .lock()
            .unwrap()
            .enqueue_message(job_available_message(1, SCALE_SET_NAME));
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let gh_state = Arc::clone(&gh.state);
        let app = build_app_with_receipt(&gh, move |_node, kind, params| {
            assert_eq!(kind, action::CI_SCALESET_RUN);
            let req: RunRequest = serde_json::from_value(params.clone()).unwrap();
            let outcome = scaleset_runner::execute(&target, &req, &OutputCancel::default());
            if outcome.is_ok() {
                gh_state
                    .lock()
                    .unwrap()
                    .enqueue_message(job_completed_message_custom(
                        99,
                        RUNNER_REQUEST_ID,
                        Some("failed"),
                        Some(500),
                        Some(&req.runner_name),
                    ));
            }
            scaleset_runner::to_action_result(Uuid::nil(), outcome)
        });
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "failed", "{op}");
            assert_eq!(op["error_code"], "scaleset.job_not_succeeded");

            let rec = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Cleaned);
            let st = gh.state.lock().unwrap();
            assert!(st.all_owned_sessions_deleted());
            assert!(st.all_created_scale_sets_deleted());
            assert_eq!(st.removed_runners, vec![500]);
        })
        .await;
    }

    // 3. JobCompleted carries mismatched runnerId -> fails `scaleset.correlation_mismatch`.
    {
        let gh = SyntheticGitHub::start();
        gh.state
            .lock()
            .unwrap()
            .enqueue_message(job_available_message(1, SCALE_SET_NAME));
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let gh_state = Arc::clone(&gh.state);
        let app = build_app_with_receipt(&gh, move |_node, kind, params| {
            assert_eq!(kind, action::CI_SCALESET_RUN);
            let req: RunRequest = serde_json::from_value(params.clone()).unwrap();
            let outcome = scaleset_runner::execute(&target, &req, &OutputCancel::default());
            if outcome.is_ok() {
                gh_state
                    .lock()
                    .unwrap()
                    .enqueue_message(job_completed_message_custom(
                        99,
                        RUNNER_REQUEST_ID,
                        Some("succeeded"),
                        Some(999_999),
                        Some(&req.runner_name),
                    ));
            }
            scaleset_runner::to_action_result(Uuid::nil(), outcome)
        });
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "failed", "{op}");
            assert_eq!(op["error_code"], "scaleset.correlation_mismatch");

            let rec = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Cleaned);
        })
        .await;
    }

    // 4. Runner exits 0, but no JobCompleted ever arrives before deadline -> fails
    //    `scaleset.completion_unverified` (never certifies success).
    {
        let gh = SyntheticGitHub::start();
        {
            let mut st = gh.state.lock().unwrap();
            st.poll_wait = Duration::from_millis(50);
            st.enqueue_message(job_available_message(1, SCALE_SET_NAME));
        }
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;

            let mut body = valid_proof_body();
            body["teardown_timeout_seconds"] = json!(10);
            let (status, reply) =
                call(&s, Method::POST, "/api/v1/ci/scaleset/proof", Some(body)).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished_within(&s, &op_id, Duration::from_secs(15)).await;
            assert_eq!(op["status"], "failed", "{op}");
            assert_eq!(op["error_code"], "scaleset.completion_unverified");

            let rec = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Cleaned);
            assert!(rec.hub_cleanup_verified);
            assert!(rec.agent_cleanup_verified);
            let st = gh.state.lock().unwrap();
            assert!(st.all_owned_sessions_deleted());
            assert!(st.all_created_scale_sets_deleted());
            assert_eq!(st.removed_runners, vec![500]);
        })
        .await;
    }
}

const PRIVATE_QUEUE_JOB_ID: &str = "11111111-2222-3333-4444-555555555555";

fn configure_private_mock(gh: &SyntheticGitHub) {
    let mut st = gh.state.lock().unwrap();
    st.installation_app_id = PRIVATE_PROOF_APP_ID;
    st.installation_id = PRIVATE_PROOF_INSTALLATION_ID;
    st.installation_org = PRIVATE_PROOF_ORGANIZATION.to_owned();
    st.installation_permissions = json!({
        "administration": "write",
        "actions": "read"
    });
    st.private_repo_response = default_private_repo_response();
    st.run_response = json!({
        "id": WORKFLOW_RUN_ID,
        "run_attempt": PRIVATE_PROOF_RUN_ATTEMPT,
        "event": PRIVATE_PROOF_EVENT,
        "actor": { "login": PRIVATE_PROOF_ACTOR },
        "triggering_actor": { "login": PRIVATE_PROOF_ACTOR },
        "path": PRIVATE_PROOF_WORKFLOW_PATH,
        "head_branch": "main",
        "head_sha": PRIVATE_PROOF_HEAD_SHA,
        "status": "queued",
        "repository": {
            "id": PRIVATE_PROOF_REPOSITORY_ID,
            "full_name": PRIVATE_PROOF_REPOSITORY,
            "private": true,
            "visibility": "private",
            "owner": {
                "id": PRIVATE_PROOF_ORGANIZATION_ID,
                "login": PRIVATE_PROOF_ORGANIZATION
            }
        },
        "head_repository": {
            "id": PRIVATE_PROOF_REPOSITORY_ID,
            "full_name": PRIVATE_PROOF_REPOSITORY,
            "private": true,
            "visibility": "private",
            "owner": {
                "id": PRIVATE_PROOF_ORGANIZATION_ID,
                "login": PRIVATE_PROOF_ORGANIZATION
            }
        }
    });
    st.jobs_response = json!({
        "total_count": 1,
        "jobs": [{
            "id": JOB_ID,
            "run_id": WORKFLOW_RUN_ID,
            "run_attempt": PRIVATE_PROOF_RUN_ATTEMPT,
            "head_sha": PRIVATE_PROOF_HEAD_SHA,
            "name": PRIVATE_PROOF_JOB_NAME,
            "status": "queued",
            "labels": [PRIVATE_PROOF_SCALE_SET_NAME]
        }]
    });
}

fn private_job_available_entry(runner_request_id: i64, message_type: &str) -> Value {
    json!({
        "messageType": message_type,
        "acquireJobUrl": "https://pipelines.actions.githubusercontent.com/acquire",
        "runnerRequestId": runner_request_id,
        "ownerName": PRIVATE_PROOF_ORGANIZATION,
        "repositoryName": PRIVATE_PROOF_REPOSITORY_NAME,
        "jobId": PRIVATE_QUEUE_JOB_ID,
        "workflowRunId": WORKFLOW_RUN_ID,
        "jobWorkflowRef": format!("{PRIVATE_PROOF_REPOSITORY}/{PRIVATE_PROOF_WORKFLOW_PATH}@{PRIVATE_PROOF_GIT_REF}"),
        "eventName": PRIVATE_PROOF_EVENT,
        "jobDisplayName": PRIVATE_PROOF_JOB_NAME,
        "requestLabels": [PRIVATE_PROOF_SCALE_SET_NAME]
    })
}

fn private_job_available_message(message_id: i64) -> Value {
    json!({
        "messageId": message_id,
        "messageType": "RunnerScaleSetJobMessages",
        "body": json!([private_job_available_entry(RUNNER_REQUEST_ID, "JobAvailable")]).to_string()
    })
}

fn private_job_completed_entry(
    runner_request_id: i64,
    runner_id: i64,
    runner_name: &str,
    result: &str,
) -> Value {
    json!({
        "messageType": "JobCompleted",
        "runnerRequestId": runner_request_id,
        "ownerName": PRIVATE_PROOF_ORGANIZATION,
        "repositoryName": PRIVATE_PROOF_REPOSITORY_NAME,
        "jobId": PRIVATE_QUEUE_JOB_ID,
        "workflowRunId": WORKFLOW_RUN_ID,
        "jobWorkflowRef": format!("{PRIVATE_PROOF_REPOSITORY}/{PRIVATE_PROOF_WORKFLOW_PATH}@{PRIVATE_PROOF_GIT_REF}"),
        "eventName": PRIVATE_PROOF_EVENT,
        "jobDisplayName": PRIVATE_PROOF_JOB_NAME,
        "runnerId": runner_id,
        "runnerName": runner_name,
        "requestLabels": null,
        "result": result
    })
}

fn private_completed_rest_jobs(runner_id: i64, runner_name: &str, conclusion: &str) -> Value {
    json!({
        "total_count": 1,
        "jobs": [{
            "id": JOB_ID,
            "run_id": WORKFLOW_RUN_ID,
            "run_attempt": PRIVATE_PROOF_RUN_ATTEMPT,
            "head_sha": PRIVATE_PROOF_HEAD_SHA,
            "name": PRIVATE_PROOF_JOB_NAME,
            "status": "completed",
            "conclusion": conclusion,
            "runner_id": runner_id,
            "runner_name": runner_name,
            "labels": [PRIVATE_PROOF_SCALE_SET_NAME]
        }]
    })
}

fn valid_private_proof_body() -> Value {
    json!({
        "node": PRIVATE_PROOF_NODE,
        "scale_set_name": PRIVATE_PROOF_SCALE_SET_NAME,
        "organization": PRIVATE_PROOF_ORGANIZATION,
        "installation_id": PRIVATE_PROOF_INSTALLATION_ID,
        "repository": PRIVATE_PROOF_REPOSITORY,
        "repository_id": PRIVATE_PROOF_REPOSITORY_ID,
        "workflow_path": PRIVATE_PROOF_WORKFLOW_PATH,
        "git_ref": PRIVATE_PROOF_GIT_REF,
        "head_sha": PRIVATE_PROOF_HEAD_SHA,
        "run_id": WORKFLOW_RUN_ID,
        "run_attempt": PRIVATE_PROOF_RUN_ATTEMPT,
        "job_name": PRIVATE_PROOF_JOB_NAME,
        "job_id": JOB_ID,
        "image_alias": IMAGE_ALIAS,
        "image_fingerprint": IMAGE_FP,
        "wait_timeout_seconds": 10,
        "job_timeout_seconds": 30,
        "teardown_timeout_seconds": 15
    })
}

async fn seed_sabre_and_private_app(s: &TestState, app_id: i64) {
    ensure_private_proof_env();
    record_serving().await;
    let now = Utc::now();
    db::insert_node(PRIVATE_PROOF_NODE, "10.44.0.77", &[], now)
        .await
        .unwrap();
    db::set_role(PRIVATE_PROOF_NODE, "app-dev", "active", now)
        .await
        .unwrap();
    let agent = s.bus.agent().unwrap();
    db::record_seal_key(PRIVATE_PROOF_NODE, &agent.seal_key(PRIVATE_PROOF_NODE))
        .await
        .unwrap();
    crate::presence::test_seen(PRIVATE_PROOF_NODE, "0.1.0", now)
        .await
        .unwrap();
    let identity = db::github::Identity {
        app_id,
        slug: "orbit-nckrtl".into(),
        name: "Orbit Nckrtl".into(),
        owner: PRIVATE_PROOF_ORGANIZATION.into(),
        owner_type: db::github::OwnerType::Organization,
        url: "https://github.com/apps/orbit-nckrtl".into(),
    };
    assert!(
        db::github::insert_app(&identity, TEST_KEY, None, None, now)
            .await
            .unwrap()
    );
}

fn build_private_app(
    gh: &SyntheticGitHub,
    target: IncusTarget,
    on_runner_success: impl Fn(&mut MockGitHubState, i64, &str) + Send + Sync + 'static,
) -> laravel::Application {
    let gh_state = Arc::clone(&gh.state);
    let callback = Arc::new(on_runner_success);
    build_app_with_receipt(gh, move |_node, kind, params| {
        assert_eq!(kind, action::CI_SCALESET_RUN);
        let req: RunRequest = serde_json::from_value(params.clone()).expect("valid RunRequest");
        let runner_name = req.runner_name.clone();
        let outcome = scaleset_runner::execute(&target, &req, &OutputCancel::default());
        if let Ok(res) = &outcome
            && res.exit_code == 0
        {
            let mut st = gh_state.lock().unwrap();
            let runner_id = st
                .runners
                .values()
                .find(|r| r.name == runner_name)
                .map(|r| r.id)
                .unwrap_or(500);
            callback(&mut st, runner_id, &runner_name);
        }
        scaleset_runner::to_action_result(Uuid::nil(), outcome)
    })
}

#[tokio::test]
async fn private_repo_proof_succeeds_end_to_end_with_independent_scoped_tokens_live_visibility_and_runner_absence()
 {
    let log_buf = logs();
    let log_start = log_buf.lock().unwrap().len();

    let gh = SyntheticGitHub::start();
    configure_private_mock(&gh);
    gh.state
        .lock()
        .unwrap()
        .enqueue_message(private_job_available_message(1));

    let (_fake_incus, _tmp, target) = setup_fake_incus(0);
    let app = build_private_app(&gh, target, |st, runner_id, runner_name| {
        st.jobs_response = private_completed_rest_jobs(runner_id, runner_name, "success");
        st.enqueue_message(json!({
            "messageId": 99,
            "messageType": "RunnerScaleSetJobMessages",
            "body": json!([private_job_completed_entry(
                RUNNER_REQUEST_ID,
                runner_id,
                runner_name,
                "succeeded"
            )])
            .to_string()
        }));
    });

    app.scope(async || {
        let s = state(&app).await;
        seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;

        let (status, accepted_body) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/proof",
            Some(valid_private_proof_body()),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted_body}");
        assert_no_canaries("POST accepted response", &accepted_body.to_string());
        let op_id = accepted_body["data"]["id"].as_str().unwrap().to_owned();

        let op = finished(&s, &op_id).await;
        assert_eq!(op["status"], "succeeded", "{op}");
        assert_no_canaries("GET operation response", &op.to_string());
        assert_eq!(op["result"]["node"], PRIVATE_PROOF_NODE);
        assert_eq!(op["result"]["scale_set_name"], PRIVATE_PROOF_SCALE_SET_NAME);
        assert_eq!(op["result"]["job_id"], JOB_ID);
        assert_eq!(op["result"]["job_name"], PRIVATE_PROOF_JOB_NAME);
        assert_eq!(op["result"]["job_result"], "succeeded");
        assert_eq!(op["result"]["teardown_verified"], true);

        let proof_row = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
        assert_eq!(proof_row.phase, Phase::Cleaned);
        assert!(proof_row.hub_cleanup_verified);
        assert!(proof_row.agent_cleanup_verified);
        assert_eq!(proof_row.repository, PRIVATE_PROOF_REPOSITORY);
        assert_eq!(proof_row.repository_id, PRIVATE_PROOF_REPOSITORY_ID);

        {
            let st = gh.state.lock().unwrap();
            // Strictly repository-scoped auth: ZERO org endpoints or org tokens.
            assert_eq!(st.org_installation_calls, 0);
            assert_eq!(st.registration_token_calls, 0);
            assert_eq!(st.repo_installation_calls, 1);
            assert_eq!(
                st.repo_metadata_calls, 2,
                "must verify live private visibility at auth AND before JIT mint"
            );
            assert_eq!(st.repo_registration_token_calls, 1);
            assert_eq!(st.runner_registration_calls, 1);
            assert_eq!(
                st.org_token_requests,
                vec![
                    json!({
                        "repository_ids": [PRIVATE_PROOF_REPOSITORY_ID],
                        "permissions": { "administration": "write" }
                    }),
                    json!({
                        "repository_ids": [PRIVATE_PROOF_REPOSITORY_ID],
                        "permissions": { "actions": "read" }
                    }),
                ]
            );
            assert_eq!(
                st.runner_registration_bodies,
                vec![json!({
                    "url": format!("{}/{PRIVATE_PROOF_REPOSITORY}", st.base_url),
                    "runner_event": "register"
                })]
            );
            // Runner absence verified even on success (removed & confirmed gone).
            assert_eq!(st.removed_runners, vec![500]);
            assert!(st.all_owned_sessions_deleted());
            assert!(st.all_created_scale_sets_deleted());
        }

        // Sealed wire order delivered to sabre; zero secrets in SQLite, wire orders, or logs.
        let agent = s.bus.agent().unwrap();
        let wire_orders = agent.wire_orders();
        assert_eq!(wire_orders.len(), 1);
        assert_eq!(wire_orders[0].node, PRIVATE_PROOF_NODE);
        assert_no_canaries(
            "wire order JSON",
            &serde_json::to_string(&wire_orders[0].order).unwrap(),
        );
        assert_operations_hold_none_of(&all_canaries()).await;
        assert_scaleset_table_holds_no_canaries().await;
        let captured = {
            let guard = log_buf.lock().unwrap();
            String::from_utf8_lossy(&guard[log_start..]).into_owned()
        };
        assert_no_canaries("captured tracing logs", &captured);
    })
    .await;
}

#[tokio::test]
async fn private_repo_auth_audience_visibility_redirects_and_app_pin_fail_closed() {
    // 1. Wrong GitHub App ID configured -> refused at admission with 409 scaleset.not_authorized.
    {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, 77).await;
            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_private_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{reply}");
            assert_eq!(reply["error"]["code"], "scaleset.not_authorized");
            let st = gh.state.lock().unwrap();
            assert_eq!(st.repo_installation_calls, 0);
            assert_eq!(st.org_installation_calls, 0);
        })
        .await;
    }

    // 2. Live visibility flip (public / internal), wrong audience/scope, and 3xx redirects all
    //    fail closed with `scaleset.not_authorized`, zero org fallback, and zero Scale Sets created.
    type Setup = Box<dyn Fn(&mut MockGitHubState)>;
    let cases: Vec<(&str, Setup)> = vec![
        (
            "live_repo_public",
            Box::new(|st| {
                st.private_repo_response["private"] = json!(false);
                st.private_repo_response["visibility"] = json!("public");
            }),
        ),
        (
            "live_repo_internal",
            Box::new(|st| {
                st.private_repo_response["private"] = json!(true);
                st.private_repo_response["visibility"] = json!("internal");
            }),
        ),
        (
            "token_audience_selection_all",
            Box::new(|st| {
                st.repo_token_override_selection = Some("all".into());
            }),
        ),
        (
            "token_extra_permission",
            Box::new(|st| {
                st.repo_token_override_permissions = Some(json!({
                    "administration": "write",
                    "contents": "read"
                }));
            }),
        ),
        (
            "repo_installation_redirect",
            Box::new(|st| st.repo_installation_redirect = true),
        ),
        (
            "repo_metadata_redirect",
            Box::new(|st| st.repo_metadata_redirect = true),
        ),
        (
            "access_tokens_redirect",
            Box::new(|st| st.access_tokens_redirect = true),
        ),
        (
            "repo_reg_token_redirect",
            Box::new(|st| st.repo_reg_token_redirect = true),
        ),
    ];

    for (label, mutate) in cases {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        mutate(&mut gh.state.lock().unwrap());
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_private_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{label}: {reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "failed", "{label}: {op}");
            assert_eq!(op["error_code"], "scaleset.not_authorized", "{label}: {op}");

            let st = gh.state.lock().unwrap();
            assert_eq!(st.org_installation_calls, 0, "{label}: zero org fallback");
            assert_eq!(
                st.registration_token_calls, 0,
                "{label}: zero org reg token"
            );
            assert!(st.scale_sets.is_empty(), "{label}: no Scale Set created");
        })
        .await;
    }
}

#[tokio::test]
async fn private_repo_isolation_redelivery_full_batch_and_ownership_guards() {
    // 1. Redelivered JobAvailable + JobAssigned in one batch + redelivered JobAvailable alongside
    //    JobCompleted -> deduplicated to 1 JIT config and succeeds cleanly.
    {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        gh.state.lock().unwrap().enqueue_message(json!({
            "messageId": 1,
            "messageType": "RunnerScaleSetJobMessages",
            "body": json!([
                private_job_available_entry(RUNNER_REQUEST_ID, "JobAvailable"),
                private_job_available_entry(RUNNER_REQUEST_ID, "JobAssigned"),
            ])
            .to_string()
        }));
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_private_app(&gh, target, |st, runner_id, runner_name| {
            st.jobs_response = private_completed_rest_jobs(runner_id, runner_name, "success");
            st.enqueue_message(json!({
                "messageId": 2,
                "messageType": "RunnerScaleSetJobMessages",
                "body": json!([
                    private_job_available_entry(RUNNER_REQUEST_ID, "JobAvailable"),
                    private_job_completed_entry(RUNNER_REQUEST_ID, runner_id, runner_name, "succeeded"),
                ])
                .to_string()
            }));
        });
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;
            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_private_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "succeeded", "{op}");
            let st = gh.state.lock().unwrap();
            assert_eq!(st.jit_configs_minted, 1);
            assert_eq!(st.removed_runners, vec![500]);
        })
        .await;
    }

    // 2. Full-batch check: JobCompleted(dispatched, succeeded) followed by a foreign job in the
    //    SAME batch MUST fail closed with `scaleset.unexpected_job` (never claim success!).
    {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        gh.state
            .lock()
            .unwrap()
            .enqueue_message(private_job_available_message(1));
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_private_app(&gh, target, |st, runner_id, runner_name| {
            st.jobs_response = private_completed_rest_jobs(runner_id, runner_name, "success");
            st.enqueue_message(json!({
                "messageId": 2,
                "messageType": "RunnerScaleSetJobMessages",
                "body": json!([
                    private_job_completed_entry(RUNNER_REQUEST_ID, runner_id, runner_name, "succeeded"),
                    private_job_available_entry(RUNNER_REQUEST_ID + 999, "JobAvailable"),
                ])
                .to_string()
            }));
        });
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;
            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_private_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "failed", "{op}");
            assert_eq!(op["error_code"], "scaleset.unexpected_job");
            let rec = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Cleaned);
        })
        .await;
    }

    // 3. Unverifiable runner ownership on success (runner missing runnerScaleSetId): MUST NOT
    //    delete the runner, MUST quarantine instead of claiming success!
    {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        {
            let mut st = gh.state.lock().unwrap();
            st.omit_runner_scale_set_id_on_get = true;
            st.enqueue_message(private_job_available_message(1));
        }
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_private_app(&gh, target, |st, runner_id, runner_name| {
            st.jobs_response = private_completed_rest_jobs(runner_id, runner_name, "success");
            st.enqueue_message(json!({
                "messageId": 2,
                "messageType": "RunnerScaleSetJobMessages",
                "body": json!([private_job_completed_entry(
                    RUNNER_REQUEST_ID,
                    runner_id,
                    runner_name,
                    "succeeded"
                )])
                .to_string()
            }));
        });
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;
            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_private_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "failed", "{op}");
            assert_eq!(op["error_code"], "scaleset.quarantined");
            let rec = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Quarantined);
            let st = gh.state.lock().unwrap();
            assert!(
                st.removed_runners.is_empty(),
                "must NEVER delete runner whose scale_set_id ownership cannot be verified"
            );
        })
        .await;
    }

    // 4. Unverifiable Scale Set ownership during teardown (`get_scale_set_by_id` fails): MUST NOT
    //    delete the Scale Set, MUST quarantine!
    {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        {
            let mut st = gh.state.lock().unwrap();
            st.fail_get_scale_set_by_id = true;
            st.run_response["actor"]["login"] = json!("untrusted-writer");
            st.enqueue_message(private_job_available_message(1));
        }
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;
            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_private_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "failed", "{op}");
            assert_eq!(op["error_code"], "scaleset.correlation_mismatch");
            let rec = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Quarantined);
            let st = gh.state.lock().unwrap();
            assert_eq!(st.jit_configs_minted, 0);
            assert!(
                !st.scale_sets[&100].deleted,
                "must NEVER delete Scale Set when ownership lookup fails"
            );
        })
        .await;
    }
}

#[tokio::test]
async fn private_repo_cancellation_cleanup_failure_and_restart_recovery() {
    // 1. Restart recovery of an interrupted private proof reuses durable tuple, uses repo-scoped
    //    auth ONLY (zero org calls), validates live private visibility, deletes ONLY owned
    //    resources, leaves foreign resources untouched, never replays, and marks `cleaned`.
    {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        let owned_ss_id = 100;
        let foreign_ss_id = 55;
        let owned_session_id = Uuid::new_v4().to_string();
        {
            let mut st = gh.state.lock().unwrap();
            st.scale_sets.insert(
                foreign_ss_id,
                MockScaleSet {
                    id: foreign_ss_id,
                    name: "sabre-existing-foreign-set".into(),
                    runner_group_id: 1,
                    deleted: false,
                },
            );
            st.scale_sets.insert(
                owned_ss_id,
                MockScaleSet {
                    id: owned_ss_id,
                    name: PRIVATE_PROOF_SCALE_SET_NAME.into(),
                    runner_group_id: 1,
                    deleted: false,
                },
            );
            st.sessions.insert(
                owned_session_id.clone(),
                MockSession {
                    scale_set_id: owned_ss_id,
                    owner_name: "orbit-hub-private-interrupted-1".into(),
                    active_token: CANARY_QUEUE_TOKEN.into(),
                    deleted: false,
                },
            );
        }
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;

            let now = Utc::now();
            let op = crate::operations::record(
                PRIVATE_PROOF_NODE,
                orbit_hub_core::operations::kinds::CI_SCALESET_PROOF,
                json!({"node": PRIVATE_PROOF_NODE, "run_id": "private-interrupted-1"}),
            )
            .await
            .unwrap();
            sdb::insert(
                &NewProofRecord {
                    operation_id: op.id,
                    run_id: "private-interrupted-1",
                    node: PRIVATE_PROOF_NODE,
                    organization: PRIVATE_PROOF_ORGANIZATION,
                    installation_id: PRIVATE_PROOF_INSTALLATION_ID,
                    repository: PRIVATE_PROOF_REPOSITORY,
                    repository_id: PRIVATE_PROOF_REPOSITORY_ID,
                    scale_set_name: PRIVATE_PROOF_SCALE_SET_NAME,
                    runner_group_id: 1,
                    owner_name: "orbit-hub-private-interrupted-1",
                    image_alias: IMAGE_ALIAS,
                    image_fingerprint: IMAGE_FP,
                },
                now,
            )
            .await
            .unwrap();
            sdb::record_scale_set_id(op.id, owned_ss_id, now)
                .await
                .unwrap();
            sdb::record_session_id(op.id, &owned_session_id, now)
                .await
                .unwrap();

            crate::operations::resume(&s).await.unwrap();

            let settled = finished(&s, &op.id.to_string()).await;
            assert_eq!(settled["status"], "failed", "{settled}");
            assert_eq!(settled["error_code"], "scaleset.interrupted_recovered");

            let rec = sdb::get(op.id).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Cleaned);
            assert!(rec.hub_cleanup_verified);
            assert!(rec.agent_cleanup_verified);

            let st = gh.state.lock().unwrap();
            assert_eq!(st.org_installation_calls, 0);
            assert_eq!(st.registration_token_calls, 0);
            assert_eq!(st.repo_installation_calls, 1);
            assert_eq!(st.repo_metadata_calls, 1);
            assert_eq!(st.repo_registration_token_calls, 1);
            assert_eq!(st.jit_configs_minted, 0);
            assert!(st.sessions[&owned_session_id].deleted);
            assert!(st.scale_sets[&owned_ss_id].deleted);
            assert!(!st.scale_sets[&foreign_ss_id].deleted);
            assert!(s.bus.agent().unwrap().runs().is_empty());
        })
        .await;
    }

    // 2. Restart recovery when live private repo became public -> FAILS CLOSED into quarantine
    //    WITHOUT deleting any Scale Set or runner, and blocks new proofs across restarts.
    {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        let owned_ss_id = 101;
        {
            let mut st = gh.state.lock().unwrap();
            st.private_repo_response["private"] = json!(false);
            st.private_repo_response["visibility"] = json!("public");
            st.scale_sets.insert(
                owned_ss_id,
                MockScaleSet {
                    id: owned_ss_id,
                    name: PRIVATE_PROOF_SCALE_SET_NAME.into(),
                    runner_group_id: 1,
                    deleted: false,
                },
            );
        }
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;

            let now = Utc::now();
            let op = crate::operations::record(
                PRIVATE_PROOF_NODE,
                orbit_hub_core::operations::kinds::CI_SCALESET_PROOF,
                json!({"node": PRIVATE_PROOF_NODE, "run_id": "private-public-flip"}),
            )
            .await
            .unwrap();
            sdb::insert(
                &NewProofRecord {
                    operation_id: op.id,
                    run_id: "private-public-flip",
                    node: PRIVATE_PROOF_NODE,
                    organization: PRIVATE_PROOF_ORGANIZATION,
                    installation_id: PRIVATE_PROOF_INSTALLATION_ID,
                    repository: PRIVATE_PROOF_REPOSITORY,
                    repository_id: PRIVATE_PROOF_REPOSITORY_ID,
                    scale_set_name: PRIVATE_PROOF_SCALE_SET_NAME,
                    runner_group_id: 1,
                    owner_name: "orbit-hub-private-public-flip",
                    image_alias: IMAGE_ALIAS,
                    image_fingerprint: IMAGE_FP,
                },
                now,
            )
            .await
            .unwrap();
            sdb::record_scale_set_id(op.id, owned_ss_id, now)
                .await
                .unwrap();

            crate::operations::resume(&s).await.unwrap();

            let settled = finished(&s, &op.id.to_string()).await;
            assert_eq!(settled["status"], "failed", "{settled}");
            assert_eq!(settled["error_code"], "scaleset.quarantined");

            let rec = sdb::get(op.id).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Quarantined);
            {
                let st = gh.state.lock().unwrap();
                assert_eq!(st.org_installation_calls, 0);
                assert!(!st.scale_sets[&owned_ss_id].deleted);
            }

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_private_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{reply}");
            assert_eq!(reply["error"]["code"], "ci.scaleset_quarantined");
        })
        .await;
    }

    // 3. Cancellation / failure with unverified Orbit Agent cleanup quarantines, while verified
    //    cleanup preserves cancellation/failure and cleans up via repo-scoped client.
    {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        gh.state
            .lock()
            .unwrap()
            .enqueue_message(private_job_available_message(1));
        let app = build_app_with_receipt(&gh, |_node, _kind, params| {
            let req: RunRequest = serde_json::from_value(params.clone()).unwrap();
            let evidence = CleanupEvidence {
                run_id: req.run_id,
                container_name: req.container_name,
                runner_name: req.runner_name,
                image_alias: req.image_alias,
                image_fingerprint: req.image_fingerprint,
                disposition: CleanupDisposition::RemovedAndAbsent,
                cleanup_verified: true,
            };
            ActionResult::failure_with_output(
                Uuid::nil(),
                ActionError::coded(
                    orbit_proto::rpc::CANCELLED,
                    "proof cancelled during execution",
                ),
                serde_json::to_value(evidence).unwrap(),
            )
        });
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_private_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "cancelled", "{op}");
            assert_eq!(op["error_code"], orbit_proto::rpc::CANCELLED);

            let rec = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Cleaned);
            assert!(rec.hub_cleanup_verified);
            assert!(rec.agent_cleanup_verified);
            let st = gh.state.lock().unwrap();
            assert_eq!(st.org_installation_calls, 0);
            assert_eq!(st.removed_runners, vec![500]);
            assert!(st.all_owned_sessions_deleted());
            assert!(st.all_created_scale_sets_deleted());
        })
        .await;
    }

    // 4. Orbit Agent failure without cleanup evidence quarantines the private proof and blocks
    //    subsequent proofs even after Hub cleanup succeeds.
    {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        gh.state
            .lock()
            .unwrap()
            .enqueue_message(private_job_available_message(1));
        let app = build_app_with_receipt(&gh, |_node, _kind, _params| {
            ActionResult::failure(
                Uuid::nil(),
                ActionError::coded("ci.runner_cleanup_failed", "container cleanup failed"),
            )
        });
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_private_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "failed", "{op}");
            assert_eq!(op["error_code"], "ci.runner_cleanup_failed");

            let rec = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Quarantined);
            assert!(rec.hub_cleanup_verified);
            assert!(!rec.agent_cleanup_verified);

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_private_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{reply}");
            assert_eq!(reply["error"]["code"], "ci.scaleset_quarantined");
        })
        .await;
    }
}

const DIRECT_ASSIGNED_UUID: &str = "0b6f1c2e-6a1d-5c3e-9f4a-2d7e8b1c3a5f";
const FOREIGN_DIRECT_UUID: &str = "99999999-8888-4777-8666-555555555555";

fn raw_private_direct_job_assigned_entry(job_id: &str) -> Value {
    json!({
        "messageType": "JobAssigned",
        "repositoryName": PRIVATE_PROOF_REPOSITORY_NAME,
        "ownerName": PRIVATE_PROOF_ORGANIZATION,
        "jobWorkflowRef": format!("{PRIVATE_PROOF_REPOSITORY}/{PRIVATE_PROOF_WORKFLOW_PATH}@{PRIVATE_PROOF_GIT_REF}"),
        "requestLabels": [PRIVATE_PROOF_SCALE_SET_NAME],
        "scaleSetAssignTime": "2026-12-15T22:55:00.179690906Z",
        "jobId": job_id,
        "runnerAssignTime": "0001-01-01T00:00:00Z",
        "finishTime": "0001-01-01T00:00:00Z",
        "jobDisplayName": PRIVATE_PROOF_JOB_NAME,
        "workflowRunId": WORKFLOW_RUN_ID,
        "eventName": PRIVATE_PROOF_EVENT,
        "queueTime": "0001-01-01T00:00:00Z",
        "runnerRequestId": 0
    })
}

fn raw_private_direct_job_started_entry(job_id: &str, runner_id: i64, runner_name: &str) -> Value {
    json!({
        "runnerId": runner_id,
        "runnerName": runner_name,
        "messageType": "JobStarted",
        "runnerRequestId": 0,
        "repositoryName": PRIVATE_PROOF_REPOSITORY_NAME,
        "ownerName": PRIVATE_PROOF_ORGANIZATION,
        "jobId": job_id,
        "jobWorkflowRef": format!("{PRIVATE_PROOF_REPOSITORY}/{PRIVATE_PROOF_WORKFLOW_PATH}@{PRIVATE_PROOF_GIT_REF}"),
        "jobDisplayName": PRIVATE_PROOF_JOB_NAME,
        "workflowRunId": WORKFLOW_RUN_ID,
        "eventName": PRIVATE_PROOF_EVENT,
        "requestLabels": [PRIVATE_PROOF_SCALE_SET_NAME],
        "queueTime": "0001-01-01T00:00:00Z",
        "scaleSetAssignTime": "2026-12-15T22:55:00.179690906Z",
        "runnerAssignTime": "2026-12-15T22:55:05.329249246Z",
        "finishTime": "0001-01-01T00:00:00Z"
    })
}

fn raw_private_direct_job_completed_entry(
    job_id: &str,
    runner_id: i64,
    runner_name: &str,
    result: &str,
) -> Value {
    json!({
        "result": result,
        "runnerId": runner_id,
        "runnerName": runner_name,
        "messageType": "JobCompleted",
        "runnerRequestId": 0,
        "repositoryName": PRIVATE_PROOF_REPOSITORY_NAME,
        "ownerName": PRIVATE_PROOF_ORGANIZATION,
        "jobId": job_id,
        "jobWorkflowRef": format!("{PRIVATE_PROOF_REPOSITORY}/{PRIVATE_PROOF_WORKFLOW_PATH}@{PRIVATE_PROOF_GIT_REF}"),
        "jobDisplayName": PRIVATE_PROOF_JOB_NAME,
        "workflowRunId": WORKFLOW_RUN_ID,
        "eventName": PRIVATE_PROOF_EVENT,
        "requestLabels": [PRIVATE_PROOF_SCALE_SET_NAME],
        "queueTime": "0001-01-01T00:00:00Z",
        "scaleSetAssignTime": "2026-12-15T22:55:00.179690906Z",
        "runnerAssignTime": "2026-12-15T22:55:05.329249246Z",
        "finishTime": "2026-12-15T22:55:14.310505275Z"
    })
}

fn raw_scaleset_envelope(message_id: i64, assigned_jobs: i64, entries: Value) -> Value {
    json!({
        "messageId": message_id,
        "messageType": "RunnerScaleSetJobMessages",
        "statistics": {
            "totalAssignedJobs": assigned_jobs,
            "totalRunningJobs": 0,
            "totalRegisteredRunners": 0,
            "totalBusyRunners": 0,
            "totalIdleRunners": 0,
            "totalAvailableJobs": 0,
            "totalAcquiredJobs": 0
        },
        "body": entries.to_string()
    })
}

#[tokio::test]
async fn private_repo_direct_job_assigned_zero_uuid_lifecycle_succeeds_without_acquire() {
    let log_buf = logs();
    let log_start = log_buf.lock().unwrap().len();

    let gh = SyntheticGitHub::start();
    configure_private_mock(&gh);
    // Sanitized GitHub.com raw direct JobAssigned envelope with explicit numeric runnerRequestId: 0
    // + valid non-nil jobId UUID (duplicated once in the same batch to prove UUID deduplication).
    gh.state
        .lock()
        .unwrap()
        .enqueue_message(raw_scaleset_envelope(
            100_000_041,
            1,
            json!([
                raw_private_direct_job_assigned_entry(DIRECT_ASSIGNED_UUID),
                raw_private_direct_job_assigned_entry(DIRECT_ASSIGNED_UUID),
            ]),
        ));

    let (_fake_incus, _tmp, target) = setup_fake_incus(0);
    let app = build_private_app(&gh, target, |st, runner_id, runner_name| {
        st.jobs_response = private_completed_rest_jobs(runner_id, runner_name, "success");
        // GitHub Cloud lifecycle trace: redelivered JobAssigned + JobStarted + JobCompleted all
        // carrying runnerRequestId: 0 and the same jobId UUID in one batch.
        st.enqueue_message(raw_scaleset_envelope(
            100_000_042,
            0,
            json!([
                raw_private_direct_job_assigned_entry(DIRECT_ASSIGNED_UUID),
                raw_private_direct_job_started_entry(DIRECT_ASSIGNED_UUID, runner_id, runner_name),
                raw_private_direct_job_completed_entry(
                    DIRECT_ASSIGNED_UUID,
                    runner_id,
                    runner_name,
                    "succeeded",
                ),
            ]),
        ));
    });

    app.scope(async || {
        let s = state(&app).await;
        seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;

        let (status, accepted_body) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/proof",
            Some(valid_private_proof_body()),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted_body}");
        assert_no_canaries("POST accepted response", &accepted_body.to_string());
        let op_id = accepted_body["data"]["id"].as_str().unwrap().to_owned();

        let op = finished(&s, &op_id).await;
        assert_eq!(op["status"], "succeeded", "{op}");
        assert_no_canaries("GET operation response", &op.to_string());
        assert_eq!(op["result"]["node"], PRIVATE_PROOF_NODE);
        assert_eq!(op["result"]["scale_set_name"], PRIVATE_PROOF_SCALE_SET_NAME);
        assert!(
            op["result"]["runner_request_id"].is_null(),
            "direct 0+UUID assignment must not invent a runner_request_id: {op}"
        );
        assert_eq!(op["result"]["queue_job_id"], DIRECT_ASSIGNED_UUID);
        assert_eq!(op["result"]["job_id"], JOB_ID);
        assert_eq!(op["result"]["job_name"], PRIVATE_PROOF_JOB_NAME);
        assert_eq!(op["result"]["job_result"], "succeeded");
        assert_eq!(op["result"]["teardown_verified"], true);

        let proof_row = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
        assert_eq!(proof_row.phase, Phase::Cleaned);
        assert_eq!(
            proof_row.runner_request_id, None,
            "SQLite runner_request_id must stay NULL on direct 0+UUID assignment"
        );
        assert!(proof_row.hub_cleanup_verified);
        assert!(proof_row.agent_cleanup_verified);

        {
            let st = gh.state.lock().unwrap();
            assert!(
                st.acquired_jobs.is_empty(),
                "direct 0+UUID JobAssigned must NEVER call acquirejobs: {:?}",
                st.acquired_jobs
            );
            assert_eq!(st.jit_configs_minted, 1);
            assert!(st.deleted_messages.contains(&100_000_041));
            assert!(st.deleted_messages.contains(&100_000_042));
            assert_eq!(st.org_installation_calls, 0);
            assert_eq!(st.registration_token_calls, 0);
            assert_eq!(st.repo_metadata_calls, 2);
            assert_eq!(st.removed_runners, vec![500]);
            assert!(st.all_owned_sessions_deleted());
            assert!(st.all_created_scale_sets_deleted());
        }

        let agent = s.bus.agent().unwrap();
        let wire_orders = agent.wire_orders();
        assert_eq!(wire_orders.len(), 1);
        assert_eq!(wire_orders[0].node, PRIVATE_PROOF_NODE);
        assert_no_canaries(
            "wire order JSON",
            &serde_json::to_string(&wire_orders[0].order).unwrap(),
        );
        assert_operations_hold_none_of(&all_canaries()).await;
        assert_scaleset_table_holds_no_canaries().await;
        let captured = {
            let guard = log_buf.lock().unwrap();
            String::from_utf8_lossy(&guard[log_start..]).into_owned()
        };
        assert_no_canaries("captured tracing logs", &captured);
    })
    .await;
}

#[tokio::test]
async fn private_repo_direct_zero_id_negative_controls_and_teardown_failure() {
    // 1. Pre-dispatch negative controls: missing/malformed runnerRequestId, negative ID, zero
    //    JobAvailable, nil/non-UUID jobId, two unrelated zero-ID UUIDs, switched positive+zero in
    //    same batch, and REST job ID mismatch. All must fail closed with 0 acquirejobs, 0 JIT
    //    mints, 0 Orbit Agent runs, verified cleanup, and safe static diagnostics.
    type Setup = Box<dyn Fn(&mut MockGitHubState)>;
    let pre_dispatch_cases: Vec<(&str, Setup, &str, &str)> = vec![
        (
            "missing_runner_request_id",
            Box::new(|st| {
                let mut entry = raw_private_direct_job_assigned_entry(DIRECT_ASSIGNED_UUID);
                entry.as_object_mut().unwrap().remove("runnerRequestId");
                st.enqueue_message(raw_scaleset_envelope(1, 1, json!([entry])));
            }),
            "scaleset.upstream_unavailable",
            "runnerRequestId=missing",
        ),
        (
            "null_runner_request_id",
            Box::new(|st| {
                let mut entry = raw_private_direct_job_assigned_entry(DIRECT_ASSIGNED_UUID);
                entry["runnerRequestId"] = Value::Null;
                st.enqueue_message(raw_scaleset_envelope(1, 1, json!([entry])));
            }),
            "scaleset.upstream_unavailable",
            "runnerRequestId=null",
        ),
        (
            "string_runner_request_id",
            Box::new(|st| {
                let mut entry = raw_private_direct_job_assigned_entry(DIRECT_ASSIGNED_UUID);
                entry["runnerRequestId"] = json!("0");
                st.enqueue_message(raw_scaleset_envelope(1, 1, json!([entry])));
            }),
            "scaleset.upstream_unavailable",
            "runnerRequestId=non_numeric",
        ),
        (
            "negative_runner_request_id",
            Box::new(|st| {
                let mut entry = raw_private_direct_job_assigned_entry(DIRECT_ASSIGNED_UUID);
                entry["runnerRequestId"] = json!(-7);
                st.enqueue_message(raw_scaleset_envelope(1, 1, json!([entry])));
            }),
            "scaleset.correlation_mismatch",
            "runnerRequestId=negative",
        ),
        (
            "zero_job_available",
            Box::new(|st| {
                let mut entry = raw_private_direct_job_assigned_entry(DIRECT_ASSIGNED_UUID);
                entry["messageType"] = json!("JobAvailable");
                st.enqueue_message(raw_scaleset_envelope(1, 1, json!([entry])));
            }),
            "scaleset.correlation_mismatch",
            "messageType=JobAvailable, runnerRequestId=zero",
        ),
        (
            "zero_job_assigned_nil_uuid",
            Box::new(|st| {
                let entry =
                    raw_private_direct_job_assigned_entry("00000000-0000-0000-0000-000000000000");
                st.enqueue_message(raw_scaleset_envelope(1, 1, json!([entry])));
            }),
            "scaleset.correlation_mismatch",
            "jobId=nil_uuid",
        ),
        (
            "zero_job_assigned_non_uuid",
            Box::new(|st| {
                let entry = raw_private_direct_job_assigned_entry("not-a-valid-uuid");
                st.enqueue_message(raw_scaleset_envelope(1, 1, json!([entry])));
            }),
            "scaleset.correlation_mismatch",
            "jobId=non_uuid",
        ),
        (
            "two_unrelated_zero_uuids_in_batch",
            Box::new(|st| {
                st.enqueue_message(raw_scaleset_envelope(
                    1,
                    2,
                    json!([
                        raw_private_direct_job_assigned_entry(DIRECT_ASSIGNED_UUID),
                        raw_private_direct_job_assigned_entry(FOREIGN_DIRECT_UUID),
                    ]),
                ));
            }),
            "scaleset.unexpected_job",
            "runnerRequestId=zero",
        ),
        (
            "switched_zero_and_positive_same_uuid_in_batch",
            Box::new(|st| {
                let mut pos = raw_private_direct_job_assigned_entry(DIRECT_ASSIGNED_UUID);
                pos["messageType"] = json!("JobAvailable");
                pos["runnerRequestId"] = json!(RUNNER_REQUEST_ID);
                st.enqueue_message(raw_scaleset_envelope(
                    1,
                    1,
                    json!([
                        raw_private_direct_job_assigned_entry(DIRECT_ASSIGNED_UUID),
                        pos,
                    ]),
                ));
            }),
            "scaleset.correlation_mismatch",
            "positive vs zero_uuid",
        ),
        (
            "rest_job_id_mismatch_after_direct_zero_assigned",
            Box::new(|st| {
                st.jobs_response["jobs"][0]["id"] = json!(JOB_ID + 1);
                st.enqueue_message(raw_scaleset_envelope(
                    1,
                    1,
                    json!([raw_private_direct_job_assigned_entry(DIRECT_ASSIGNED_UUID)]),
                ));
            }),
            "scaleset.correlation_mismatch",
            "approved job selector",
        ),
    ];

    for (label, setup, expected_code, expected_diag) in pre_dispatch_cases {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        setup(&mut gh.state.lock().unwrap());
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);

        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_private_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{label}: {reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "failed", "{label}: {op}");
            assert_eq!(op["error_code"], expected_code, "{label}: {op}");
            let err_msg = op["error"].as_str().unwrap_or_default();
            assert!(
                err_msg.contains(expected_diag),
                "{label}: expected diagnostic {expected_diag:?} in {err_msg:?}"
            );
            assert_no_canaries(label, &op.to_string());

            let rec = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Cleaned, "{label}");
            assert_eq!(rec.runner_request_id, None, "{label}");
            assert!(rec.hub_cleanup_verified, "{label}");
            assert!(rec.agent_cleanup_verified, "{label}");

            let st = gh.state.lock().unwrap();
            assert!(st.acquired_jobs.is_empty(), "{label}: zero acquirejobs");
            assert_eq!(st.jit_configs_minted, 0, "{label}: zero JIT mints");
            assert!(
                s.bus.agent().unwrap().runs().is_empty(),
                "{label}: zero Orbit Agent runs"
            );
            assert!(st.all_owned_sessions_deleted(), "{label}");
            assert!(st.all_created_scale_sets_deleted(), "{label}");
        })
        .await;
    }

    // 2. Public scope must STILL reject zero JobAssigned even with a valid non-nil UUID.
    {
        let gh = SyntheticGitHub::start();
        let entry = json!({
            "messageType": "JobAssigned",
            "runnerRequestId": 0,
            "ownerName": APPROVED_ORGANIZATION,
            "repositoryName": "orbit",
            "jobId": DIRECT_ASSIGNED_UUID,
            "workflowRunId": WORKFLOW_RUN_ID,
            "jobWorkflowRef": format!("{APPROVED_REPOSITORY}/{WORKFLOW_PATH}@{GIT_REF}"),
            "jobDisplayName": JOB_NAME,
            "requestLabels": [SCALE_SET_NAME]
        });
        gh.state
            .lock()
            .unwrap()
            .enqueue_message(raw_scaleset_envelope(1, 1, json!([entry])));
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "failed", "{op}");
            assert_eq!(op["error_code"], "scaleset.correlation_mismatch");
            let st = gh.state.lock().unwrap();
            assert!(st.acquired_jobs.is_empty());
            assert_eq!(st.jit_configs_minted, 0);
            assert!(st.all_owned_sessions_deleted());
            assert!(st.all_created_scale_sets_deleted());
        })
        .await;
    }

    // 3. Post-dispatch completion negative controls on direct 0+UUID:
    //    (a) foreign zero-ID UUID in same completion batch -> `scaleset.unexpected_job`
    //    (b) switched positive runnerRequestId on JobCompleted -> `scaleset.correlation_mismatch`
    //    (c) zero JobAvailable redelivered during completion -> `scaleset.correlation_mismatch`
    type CompletionHook = Box<dyn Fn(&mut MockGitHubState, i64, &str) + Send + Sync>;
    let post_dispatch_cases: Vec<(&str, CompletionHook, &str)> = vec![
        (
            "foreign_zero_uuid_in_completion_batch",
            Box::new(|st, runner_id, runner_name| {
                st.jobs_response = private_completed_rest_jobs(runner_id, runner_name, "success");
                st.enqueue_message(raw_scaleset_envelope(
                    2,
                    0,
                    json!([
                        raw_private_direct_job_completed_entry(
                            DIRECT_ASSIGNED_UUID,
                            runner_id,
                            runner_name,
                            "succeeded",
                        ),
                        raw_private_direct_job_completed_entry(
                            FOREIGN_DIRECT_UUID,
                            runner_id,
                            runner_name,
                            "succeeded",
                        ),
                    ]),
                ));
            }),
            "scaleset.unexpected_job",
        ),
        (
            "switched_positive_request_id_on_completion",
            Box::new(|st, runner_id, runner_name| {
                st.jobs_response = private_completed_rest_jobs(runner_id, runner_name, "success");
                let mut switched = raw_private_direct_job_completed_entry(
                    DIRECT_ASSIGNED_UUID,
                    runner_id,
                    runner_name,
                    "succeeded",
                );
                switched["runnerRequestId"] = json!(RUNNER_REQUEST_ID);
                st.enqueue_message(raw_scaleset_envelope(2, 0, json!([switched])));
            }),
            "scaleset.correlation_mismatch",
        ),
        (
            "zero_job_available_during_completion",
            Box::new(|st, runner_id, runner_name| {
                st.jobs_response = private_completed_rest_jobs(runner_id, runner_name, "success");
                let mut zero_avail = raw_private_direct_job_assigned_entry(DIRECT_ASSIGNED_UUID);
                zero_avail["messageType"] = json!("JobAvailable");
                st.enqueue_message(raw_scaleset_envelope(
                    2,
                    0,
                    json!([
                        zero_avail,
                        raw_private_direct_job_completed_entry(
                            DIRECT_ASSIGNED_UUID,
                            runner_id,
                            runner_name,
                            "succeeded",
                        ),
                    ]),
                ));
            }),
            "scaleset.correlation_mismatch",
        ),
    ];

    for (label, hook, expected_code) in post_dispatch_cases {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        gh.state
            .lock()
            .unwrap()
            .enqueue_message(raw_scaleset_envelope(
                1,
                1,
                json!([raw_private_direct_job_assigned_entry(DIRECT_ASSIGNED_UUID)]),
            ));
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_private_app(&gh, target, move |st, rid, rname| hook(st, rid, rname));
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_private_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{label}: {reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "failed", "{label}: {op}");
            assert_eq!(op["error_code"], expected_code, "{label}: {op}");

            let rec = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Cleaned, "{label}");
            assert_eq!(rec.runner_request_id, None, "{label}");
            let st = gh.state.lock().unwrap();
            assert!(st.acquired_jobs.is_empty(), "{label}: zero acquirejobs");
            assert_eq!(st.jit_configs_minted, 1, "{label}");
            assert_eq!(st.removed_runners, vec![500], "{label}");
            assert!(st.all_owned_sessions_deleted(), "{label}");
            assert!(st.all_created_scale_sets_deleted(), "{label}");
        })
        .await;
    }

    // 4. Teardown failure path on direct 0+UUID lifecycle -> fails closed into quarantine and
    //    blocks subsequent proofs with `409 ci.scaleset_quarantined`.
    {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        {
            let mut st = gh.state.lock().unwrap();
            st.fail_delete_scale_set = true;
            st.enqueue_message(raw_scaleset_envelope(
                1,
                1,
                json!([raw_private_direct_job_assigned_entry(DIRECT_ASSIGNED_UUID)]),
            ));
        }
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_private_app(&gh, target, |st, runner_id, runner_name| {
            st.jobs_response = private_completed_rest_jobs(runner_id, runner_name, "success");
            st.enqueue_message(raw_scaleset_envelope(
                2,
                0,
                json!([
                    raw_private_direct_job_started_entry(
                        DIRECT_ASSIGNED_UUID,
                        runner_id,
                        runner_name,
                    ),
                    raw_private_direct_job_completed_entry(
                        DIRECT_ASSIGNED_UUID,
                        runner_id,
                        runner_name,
                        "succeeded",
                    ),
                ]),
            ));
        });
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_private_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "failed", "{op}");
            assert_eq!(op["error_code"], "scaleset.quarantined");

            let rec = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Quarantined);
            assert_eq!(rec.runner_request_id, None);
            assert!(!rec.hub_cleanup_verified);
            assert!(rec.agent_cleanup_verified);
            {
                let st = gh.state.lock().unwrap();
                assert!(st.acquired_jobs.is_empty());
                assert_eq!(st.jit_configs_minted, 1);
                assert_eq!(st.removed_runners, vec![500]);
            }

            let (blocked_status, blocked_body) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_private_proof_body()),
            )
            .await;
            assert_eq!(blocked_status, StatusCode::CONFLICT, "{blocked_body}");
            assert_eq!(blocked_body["error"]["code"], "ci.scaleset_quarantined");
            assert_operations_hold_none_of(&all_canaries()).await;
            assert_scaleset_table_holds_no_canaries().await;
        })
        .await;
    }
}

const INCIDENT_OPERATION_ID: &str = "1d8998a2-e691-4fe1-9aa9-b55af651ac21";
const INCIDENT_WORKFLOW_RUN_ID: i64 = 49_670_751_100;
const INCIDENT_JOB_ID: i64 = 152_993_940_910;

fn incident_proof_input(run_id: &str) -> Value {
    json!({
        "run_id": run_id,
        "node": PRIVATE_PROOF_NODE,
        "scale_set_name": PRIVATE_PROOF_SCALE_SET_NAME,
        "organization": PRIVATE_PROOF_ORGANIZATION,
        "installation_id": PRIVATE_PROOF_INSTALLATION_ID,
        "repository": PRIVATE_PROOF_REPOSITORY,
        "repository_id": PRIVATE_PROOF_REPOSITORY_ID,
        "workflow_path": PRIVATE_PROOF_WORKFLOW_PATH,
        "git_ref": PRIVATE_PROOF_GIT_REF,
        "head_sha": PRIVATE_PROOF_HEAD_SHA,
        "workflow_run_id": INCIDENT_WORKFLOW_RUN_ID,
        "run_attempt": PRIVATE_PROOF_RUN_ATTEMPT,
        "job_name": PRIVATE_PROOF_JOB_NAME,
        "job_id": INCIDENT_JOB_ID,
        "image_alias": IMAGE_ALIAS,
        "image_fingerprint": IMAGE_FP,
        "limits": {
            "cpu": 2,
            "memory_mib": 2048,
            "processes": 256,
            "root_disk_gib": 10
        },
        "wait_timeout_seconds": 120,
        "job_timeout_seconds": 300,
        "teardown_timeout_seconds": 60
    })
}

async fn seed_incident_quarantined_proof(
    op_id: Uuid,
    run_id: &str,
    scale_set_id: i64,
    session_id: &str,
) -> db::Operation {
    let now = Utc::now();
    let now_ts = db::ts(now);
    let input = incident_proof_input(run_id);
    db::sql(
        "INSERT INTO operations (id, node, kind, params, status, error, error_code, created_at, finished_at)
         VALUES (?1, ?2, ?3, ?4, 'failed', ?5, 'scaleset.correlation_mismatch', ?6, ?6)",
    )
    .unwrap()
    .bind(op_id.to_string())
    .bind(PRIVATE_PROOF_NODE)
    .bind(orbit_hub_core::operations::kinds::CI_SCALESET_PROOF)
    .bind(input.to_string())
    .bind("JobAssigned had zero runnerRequestId before direct UUID support")
    .bind(&now_ts)
    .insert()
    .await
    .unwrap();

    let owner_name = format!("orbit-hub-{run_id}");
    sdb::insert(
        &NewProofRecord {
            operation_id: op_id,
            run_id,
            node: PRIVATE_PROOF_NODE,
            organization: PRIVATE_PROOF_ORGANIZATION,
            installation_id: PRIVATE_PROOF_INSTALLATION_ID,
            repository: PRIVATE_PROOF_REPOSITORY,
            repository_id: PRIVATE_PROOF_REPOSITORY_ID,
            scale_set_name: PRIVATE_PROOF_SCALE_SET_NAME,
            runner_group_id: 1,
            owner_name: &owner_name,
            image_alias: IMAGE_ALIAS,
            image_fingerprint: IMAGE_FP,
        },
        now,
    )
    .await
    .unwrap();
    sdb::record_scale_set_id(op_id, scale_set_id, now)
        .await
        .unwrap();
    sdb::record_session_id(op_id, session_id, now)
        .await
        .unwrap();
    sdb::mark_quarantined(
        op_id,
        false,
        true,
        &format!("hub cleanup unverified: get runner scale set {scale_set_id} failed (HTTP 204)"),
        now,
    )
    .await
    .unwrap();

    db::get_operation(op_id).await.unwrap().unwrap()
}

fn assert_original_failed_op_unchanged(before: &db::Operation, after: &db::Operation) {
    assert_eq!(after.id, before.id);
    assert_eq!(after.node, before.node);
    assert_eq!(after.kind, before.kind);
    assert_eq!(after.input, before.input);
    assert_eq!(after.status, db::Status::Failed);
    assert_eq!(after.error, before.error);
    assert_eq!(after.error_code, before.error_code);
    assert_eq!(after.result, before.result);
    assert_eq!(after.created_at, before.created_at);
    assert_eq!(after.finished_at, before.finished_at);
}

#[tokio::test]
async fn guarded_cleanup_synthetic_incident_reproduction_verified_absence_and_owned_present() {
    let incident_id: Uuid = INCIDENT_OPERATION_ID.parse().unwrap();

    // 1. Exact incident reproduction: initial GET by ID returns HTTP 204, both strict 200
    //    ListRunnerScaleSets (group only) and exact-name GetRunnerScaleSet agree on absence
    //    (tested both on empty scope and with an unrelated valid scale set present).
    for with_unrelated_set in [false, true] {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        let session_id = Uuid::new_v4().to_string();
        {
            let mut st = gh.state.lock().unwrap();
            st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
            if with_unrelated_set {
                st.scale_sets.insert(
                    99,
                    MockScaleSet {
                        id: 99,
                        name: "orbit-ci-unrelated-other".into(),
                        runner_group_id: 1,
                        deleted: false,
                    },
                );
            }
        }
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;
            let orig_before =
                seed_incident_quarantined_proof(incident_id, "proof-1d8998a2e691", 1, &session_id)
                    .await;

            // Before cleanup, normal proof admission is blocked by quarantine.
            let (blocked_status, blocked_body) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_private_proof_body()),
            )
            .await;
            assert_eq!(blocked_status, StatusCode::CONFLICT, "{blocked_body}");
            assert_eq!(blocked_body["error"]["code"], "ci.scaleset_quarantined");

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof/cleanup",
                Some(json!({ "operation_id": INCIDENT_OPERATION_ID })),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let cleanup_op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            assert_ne!(cleanup_op_id, INCIDENT_OPERATION_ID);

            let settled = finished(&s, &cleanup_op_id).await;
            assert_eq!(settled["status"], "succeeded", "{settled}");
            assert_eq!(settled["kind"], "ci.scaleset_proof_cleanup");
            let result = &settled["result"];
            assert_eq!(result["target_operation_id"], INCIDENT_OPERATION_ID);
            assert_eq!(result["scale_set_id"], 1);
            assert_eq!(result["scale_set_name"], PRIVATE_PROOF_SCALE_SET_NAME);
            assert_eq!(result["runner_group_id"], 1);
            assert_eq!(result["session_id"], session_id);
            assert_eq!(result["initial_lookup"], "absent_cross_checked_after204");
            assert_eq!(result["session_delete_attempted"], false);
            assert_eq!(result["scale_set_delete_attempted"], false);
            assert!(result.get("post_delete_lookup").is_none());
            assert_eq!(result["hub_cleanup_verified"], true);
            assert_eq!(result["agent_cleanup_verified"], true);
            assert_eq!(result["quarantine_released"], true);

            // Original failed Operation is completely untouched.
            let orig_after = db::get_operation(incident_id).await.unwrap().unwrap();
            assert_original_failed_op_unchanged(&orig_before, &orig_after);

            // Durable proof record is conditionally released to `cleaned`.
            let rec = sdb::get(incident_id).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Cleaned);
            assert!(rec.hub_cleanup_verified);
            assert!(rec.agent_cleanup_verified);
            assert_eq!(rec.quarantine_reason, None);

            // Verify repo-limited recovery auth ONLY, strict 200 cross-check, zero mutations,
            // zero JIT, zero Orbit Agent orders.
            {
                let st = gh.state.lock().unwrap();
                assert_eq!(st.org_installation_calls, 0);
                assert_eq!(st.registration_token_calls, 0);
                assert_eq!(st.repo_installation_calls, 1);
                assert_eq!(st.repo_metadata_calls, 1);
                assert_eq!(st.repo_registration_token_calls, 1);
                assert_eq!(st.get_by_id_calls, 1);
                assert_eq!(st.list_group_only_calls, 1);
                assert_eq!(st.list_by_name_calls, 1);
                assert_eq!(st.create_scale_set_calls, 0);
                assert_eq!(st.create_session_calls, 0);
                assert!(st.delete_session_calls.is_empty());
                assert!(st.delete_scale_set_calls.is_empty());
                assert!(st.acquired_jobs.is_empty());
                assert_eq!(st.jit_configs_minted, 0);
                if with_unrelated_set {
                    assert!(!st.scale_sets[&99].deleted);
                }
            }
            assert!(
                s.bus.agent().unwrap().wire_orders().is_empty(),
                "pre-JIT cleanup must never dispatch any Orbit Agent order"
            );

            // Safe duplicate handling: calling cleanup again returns 409 scaleset.already_cleaned
            // without creating a new Operation or contacting GitHub.
            let ops_before_dup = operation_count().await;
            let (dup_status, dup_body) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof/cleanup",
                Some(json!({ "operation_id": INCIDENT_OPERATION_ID })),
            )
            .await;
            assert_eq!(dup_status, StatusCode::CONFLICT, "{dup_body}");
            assert_eq!(dup_body["error"]["code"], "scaleset.already_cleaned");
            assert_eq!(operation_count().await, ops_before_dup);
            assert_eq!(gh.state.lock().unwrap().repo_installation_calls, 1);

            assert_operations_hold_none_of(&all_canaries()).await;
            assert_scaleset_table_holds_no_canaries().await;
        })
        .await;
    }

    // 2. Owned Scale Set & session ARE present on GitHub -> deletes exact owned session and set,
    //    leaves foreign Scale Set untouched, and confirms post-delete absence on both HTTP 204
    //    (strict 200 cross-check) and HTTP 404.
    for (post_delete_mode, expected_post_lookup) in [
        (
            GetByIdMode::Return204WhenAbsent,
            "absent_cross_checked_after204",
        ),
        (GetByIdMode::Normal, "absent_not_found"),
    ] {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        let session_id = Uuid::new_v4().to_string();
        let run_id = "proof-owned-present-1";
        {
            let mut st = gh.state.lock().unwrap();
            st.get_scale_set_by_id_mode = post_delete_mode;
            st.scale_sets.insert(
                55,
                MockScaleSet {
                    id: 55,
                    name: "orbit-ci-foreign-untouched".into(),
                    runner_group_id: 1,
                    deleted: false,
                },
            );
            st.scale_sets.insert(
                1,
                MockScaleSet {
                    id: 1,
                    name: PRIVATE_PROOF_SCALE_SET_NAME.into(),
                    runner_group_id: 1,
                    deleted: false,
                },
            );
            st.sessions.insert(
                session_id.clone(),
                MockSession {
                    scale_set_id: 1,
                    owner_name: format!("orbit-hub-{run_id}"),
                    active_token: CANARY_QUEUE_TOKEN.into(),
                    deleted: false,
                },
            );
        }
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;
            let orig_before =
                seed_incident_quarantined_proof(incident_id, run_id, 1, &session_id).await;

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof/cleanup",
                Some(json!({ "operation_id": INCIDENT_OPERATION_ID })),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let cleanup_op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let settled = finished(&s, &cleanup_op_id).await;
            assert_eq!(settled["status"], "succeeded", "{settled}");
            let result = &settled["result"];
            assert_eq!(result["initial_lookup"], "present_owned");
            assert_eq!(result["session_delete_attempted"], true);
            assert_eq!(result["scale_set_delete_attempted"], true);
            assert_eq!(result["post_delete_lookup"], expected_post_lookup);
            assert_eq!(result["quarantine_released"], true);

            let orig_after = db::get_operation(incident_id).await.unwrap().unwrap();
            assert_original_failed_op_unchanged(&orig_before, &orig_after);
            let rec = sdb::get(incident_id).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Cleaned);

            let st = gh.state.lock().unwrap();
            assert!(st.scale_sets[&1].deleted, "owned Scale Set must be deleted");
            assert!(st.sessions[&session_id].deleted, "owned session deleted");
            assert!(
                !st.scale_sets[&55].deleted,
                "foreign Scale Set must remain untouched"
            );
            assert_eq!(st.delete_scale_set_calls, vec![1]);
            assert_eq!(st.delete_session_calls, vec![(1, session_id.clone())]);
            assert_eq!(st.create_scale_set_calls, 0);
            assert_eq!(st.create_session_calls, 0);
            assert_eq!(st.jit_configs_minted, 0);
            assert!(s.bus.agent().unwrap().wire_orders().is_empty());
        })
        .await;
    }
}

#[tokio::test]
async fn guarded_cleanup_204_variants_same_name_replacement_and_foreign_preserve_quarantine() {
    let incident_id: Uuid = INCIDENT_OPERATION_ID.parse().unwrap();

    type MockSetup = Box<dyn Fn(&mut MockGitHubState)>;
    let cases: Vec<(&str, MockSetup, &str)> = vec![
        (
            "same_name_replacement_on_204",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
                st.scale_sets.insert(
                    2,
                    MockScaleSet {
                        id: 2,
                        name: PRIVATE_PROOF_SCALE_SET_NAME.into(),
                        runner_group_id: 1,
                        deleted: false,
                    },
                );
            }),
            "foreign same-name scale set id 2",
        ),
        (
            "moved_or_renamed_id_on_204",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::Return204Always;
                st.scale_sets.insert(
                    1,
                    MockScaleSet {
                        id: 1,
                        name: "orbit-ci-renamed-elsewhere".into(),
                        runner_group_id: 1,
                        deleted: false,
                    },
                );
            }),
            "still contains scale set id 1",
        ),
        (
            "exact_owned_still_listed_contradicting_204",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::Return204Always;
                st.scale_sets.insert(
                    1,
                    MockScaleSet {
                        id: 1,
                        name: PRIVATE_PROOF_SCALE_SET_NAME.into(),
                        runner_group_id: 1,
                        deleted: false,
                    },
                );
            }),
            "conflicting evidence",
        ),
        (
            "list_empty_but_exact_name_returns_replacement",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
                st.list_by_name_override = Some(MockListOverride {
                    status: StatusCode::OK,
                    headers: vec![],
                    raw_body: json!({
                        "count": 1,
                        "value": [{
                            "id": 2,
                            "name": PRIVATE_PROOF_SCALE_SET_NAME,
                            "runnerGroupId": 1
                        }]
                    })
                    .to_string(),
                });
            }),
            "exact-name lookup",
        ),
        (
            "list_returns_204_instead_of_200",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
                st.list_group_only_override = Some(MockListOverride {
                    status: StatusCode::NO_CONTENT,
                    headers: vec![],
                    raw_body: String::new(),
                });
            }),
            "HTTP 204",
        ),
        (
            "malformed_empty_object",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
                st.list_group_only_override = Some(MockListOverride {
                    status: StatusCode::OK,
                    headers: vec![],
                    raw_body: "{}".into(),
                });
            }),
            "missing or invalid integer count",
        ),
        (
            "malformed_null_value",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
                st.list_group_only_override = Some(MockListOverride {
                    status: StatusCode::OK,
                    headers: vec![],
                    raw_body: r#"{"count":0,"value":null}"#.into(),
                });
            }),
            "missing or non-array value",
        ),
        (
            "malformed_missing_count",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
                st.list_by_name_override = Some(MockListOverride {
                    status: StatusCode::OK,
                    headers: vec![],
                    raw_body: r#"{"value":[]}"#.into(),
                });
            }),
            "missing or invalid integer count",
        ),
        (
            "contradictory_count_1_with_empty_value",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
                st.list_group_only_override = Some(MockListOverride {
                    status: StatusCode::OK,
                    headers: vec![],
                    raw_body: r#"{"count":1,"value":[]}"#.into(),
                });
            }),
            "contradictory count",
        ),
        (
            "contradictory_count_0_with_non_empty_value",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
                st.list_group_only_override = Some(MockListOverride {
                    status: StatusCode::OK,
                    headers: vec![],
                    raw_body: json!({
                        "count": 0,
                        "value": [{"id": 99, "name": "orbit-ci-other", "runnerGroupId": 1}]
                    })
                    .to_string(),
                });
            }),
            "contradictory count",
        ),
        (
            "pagination_header_continuation_token",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
                st.list_group_only_override = Some(MockListOverride {
                    status: StatusCode::OK,
                    headers: vec![("x-ms-continuationtoken".into(), "next-page-token".into())],
                    raw_body: r#"{"count":0,"value":[]}"#.into(),
                });
            }),
            "pagination",
        ),
        (
            "pagination_header_link",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
                st.list_group_only_override = Some(MockListOverride {
                    status: StatusCode::OK,
                    headers: vec![("link".into(), "<https://example/p2>; rel=\"next\"".into())],
                    raw_body: r#"{"count":0,"value":[]}"#.into(),
                });
            }),
            "pagination",
        ),
        (
            "pagination_body_has_more",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
                st.list_group_only_override = Some(MockListOverride {
                    status: StatusCode::OK,
                    headers: vec![],
                    raw_body: r#"{"count":0,"value":[],"hasMore":true}"#.into(),
                });
            }),
            "truncated",
        ),
        (
            "pagination_header_total_count_mismatch",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
                st.list_group_only_override = Some(MockListOverride {
                    status: StatusCode::OK,
                    headers: vec![("x-total-count".into(), "2".into())],
                    raw_body: r#"{"count":0,"value":[]}"#.into(),
                });
            }),
            "x-total-count",
        ),
        (
            "duplicate_ids_in_list",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
                st.list_group_only_override = Some(MockListOverride {
                    status: StatusCode::OK,
                    headers: vec![],
                    raw_body: json!({
                        "count": 2,
                        "value": [
                            {"id": 99, "name": "orbit-ci-a", "runnerGroupId": 1},
                            {"id": 99, "name": "orbit-ci-b", "runnerGroupId": 1}
                        ]
                    })
                    .to_string(),
                });
            }),
            "duplicate scale set id",
        ),
        (
            "invalid_item_missing_group_id",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
                st.list_group_only_override = Some(MockListOverride {
                    status: StatusCode::OK,
                    headers: vec![],
                    raw_body: json!({
                        "count": 1,
                        "value": [{"id": 99, "name": "orbit-ci-a"}]
                    })
                    .to_string(),
                });
            }),
            "runnerGroupId",
        ),
        (
            "out_of_group_item_in_list",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
                st.list_group_only_override = Some(MockListOverride {
                    status: StatusCode::OK,
                    headers: vec![],
                    raw_body: json!({
                        "count": 1,
                        "value": [{"id": 99, "name": "orbit-ci-a", "runnerGroupId": 2}]
                    })
                    .to_string(),
                });
            }),
            "out-of-group",
        ),
        (
            "get_by_id_500_upstream_error",
            Box::new(|st| {
                st.fail_get_scale_set_by_id = true;
            }),
            "initial get runner scale set 1 failed (HTTP 500)",
        ),
        (
            "get_by_id_204_with_exact_name_lookup_500",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
                st.list_by_name_override = Some(MockListOverride {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    headers: vec![],
                    raw_body: String::new(),
                });
            }),
            "initial get runner scale set 1 returned HTTP 204 and exact-name lookup failed",
        ),
        (
            "get_by_id_200_null_body",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::Return200NullWhenAbsent;
            }),
            "initial get runner scale set 1 returned null body",
        ),
        (
            "foreign_mismatched_name_on_200",
            Box::new(|st| {
                st.get_scale_set_by_id_mode =
                    GetByIdMode::ReturnMismatchedName("orbit-ci-foreign".into());
            }),
            "refusing to delete foreign resource",
        ),
        (
            "foreign_mismatched_group_on_200",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::ReturnMismatchedGroup(2);
            }),
            "refusing to delete foreign resource",
        ),
        (
            "foreign_mismatched_id_on_200",
            Box::new(|st| {
                st.get_scale_set_by_id_mode = GetByIdMode::ReturnMismatchedId(2);
            }),
            "refusing to delete foreign resource",
        ),
    ];

    for (label, setup, expected_substr) in cases {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        setup(&mut gh.state.lock().unwrap());
        let session_id = Uuid::new_v4().to_string();
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;
            let orig_before =
                seed_incident_quarantined_proof(incident_id, "proof-guard-case", 1, &session_id)
                    .await;
            let rec_before = sdb::get(incident_id).await.unwrap().unwrap();

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof/cleanup",
                Some(json!({ "operation_id": INCIDENT_OPERATION_ID })),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{label}: {reply}");
            let cleanup_op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let settled = finished(&s, &cleanup_op_id).await;
            assert_eq!(settled["status"], "failed", "{label}: {settled}");
            let err_text = settled["error"].as_str().unwrap_or_default();
            assert!(
                err_text.contains(expected_substr),
                "{label}: expected {expected_substr:?} in {err_text:?}"
            );

            // Quarantine and original failed Operation MUST remain completely untouched, with ZERO
            // deletions of any Scale Set or session.
            let rec_after = sdb::get(incident_id).await.unwrap().unwrap();
            assert_eq!(rec_after, rec_before, "{label}: quarantine row changed");
            let orig_after = db::get_operation(incident_id).await.unwrap().unwrap();
            assert_original_failed_op_unchanged(&orig_before, &orig_after);
            let st = gh.state.lock().unwrap();
            assert!(
                st.delete_scale_set_calls.is_empty(),
                "{label}: must NEVER delete Scale Set on 204/name/foreign mismatch"
            );
            assert!(
                st.delete_session_calls.is_empty(),
                "{label}: must NEVER delete session on 204/name/foreign mismatch"
            );
            assert!(
                st.scale_sets.values().all(|ss| !ss.deleted),
                "{label}: no scale set may be marked deleted"
            );
        })
        .await;
    }

    // Post-delete diagnostics & quarantine preservation:
    // A) Post-delete 204 with failing/paginated listing carries "post-delete" and preserves quarantine.
    // B) Post-delete still-present carries "post-delete" and preserves quarantine.
    for (label, mode, list_ov, expected_substr) in [
        (
            "post_delete_204_with_paginated_listing",
            GetByIdMode::Return204WhenAbsent,
            Some(MockListOverride {
                status: StatusCode::OK,
                headers: vec![("x-ms-continuationtoken".into(), "tok".into())],
                raw_body: r#"{"count":0,"value":[]}"#.into(),
            }),
            "post-delete get runner scale set 1",
        ),
        (
            "post_delete_still_exists",
            GetByIdMode::RemainPresentAfterDelete,
            None,
            "post-delete get runner scale set 1 still exists",
        ),
    ] {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        let session_id = Uuid::new_v4().to_string();
        {
            let mut st = gh.state.lock().unwrap();
            st.get_scale_set_by_id_mode = mode;
            st.list_group_only_override = list_ov;
            st.scale_sets.insert(
                1,
                MockScaleSet {
                    id: 1,
                    name: PRIVATE_PROOF_SCALE_SET_NAME.into(),
                    runner_group_id: 1,
                    deleted: false,
                },
            );
            st.sessions.insert(
                session_id.clone(),
                MockSession {
                    scale_set_id: 1,
                    owner_name: "orbit-hub-proof-post-del".into(),
                    active_token: CANARY_QUEUE_TOKEN.into(),
                    deleted: false,
                },
            );
        }
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;
            let orig_before =
                seed_incident_quarantined_proof(incident_id, "proof-post-del", 1, &session_id)
                    .await;
            let rec_before = sdb::get(incident_id).await.unwrap().unwrap();

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof/cleanup",
                Some(json!({ "operation_id": INCIDENT_OPERATION_ID })),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{label}: {reply}");
            let cleanup_op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let settled = finished(&s, &cleanup_op_id).await;
            assert_eq!(settled["status"], "failed", "{label}: {settled}");
            let err_text = settled["error"].as_str().unwrap_or_default();
            assert!(
                err_text.contains(expected_substr),
                "{label}: expected {expected_substr:?} in {err_text:?}"
            );
            assert_eq!(sdb::get(incident_id).await.unwrap().unwrap(), rec_before);
            let orig_after = db::get_operation(incident_id).await.unwrap().unwrap();
            assert_original_failed_op_unchanged(&orig_before, &orig_after);
        })
        .await;
    }
}

#[tokio::test]
async fn guarded_cleanup_guards_authorization_idempotency_concurrency_drift_and_interruption() {
    let incident_id: Uuid = INCIDENT_OPERATION_ID.parse().unwrap();

    // 1. Authorization, input validation, missing/wrong App ID, and eligibility guards.
    {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            record_serving().await;

            // Ungranted enrolled peer -> 403 node_access.required, zero Operations.
            let now = Utc::now();
            db::insert_node_with_settings(
                "ungranted-peer",
                "10.99.0.55",
                &[],
                &orbit_proto::RoleSettings::default(),
                Some("10.44.0.55"),
                now,
            )
            .await
            .unwrap();
            let res_ungranted = s
                .app
                .post("/api/v1/ci/scaleset/proof/cleanup")
                .with_ip([10, 44, 0, 55])
                .json(json!({ "operation_id": INCIDENT_OPERATION_ID }))
                .await;
            assert_eq!(
                res_ungranted.status(),
                StatusCode::FORBIDDEN,
                "{}",
                res_ungranted.text()
            );
            let ungranted_body: Value = serde_json::from_str(&res_ungranted.text()).unwrap();
            assert_eq!(ungranted_body["error"]["code"], "node_access.required");

            // Invalid inputs (unknown fields, nil UUID, missing operation_id) -> 422.
            for bad in [
                json!({}),
                json!({ "operation_id": Uuid::nil().to_string() }),
                json!({ "operation_id": INCIDENT_OPERATION_ID, "force": true }),
                json!({ "operation_id": INCIDENT_OPERATION_ID, "repository": PRIVATE_PROOF_REPOSITORY }),
                json!({ "operation_id": INCIDENT_OPERATION_ID, "token": "secret" }),
            ] {
                let (st_code, body) = call(
                    &s,
                    Method::POST,
                    "/api/v1/ci/scaleset/proof/cleanup",
                    Some(bad),
                )
                .await;
                assert_eq!(st_code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
                assert_eq!(body["error"]["code"], "validation.failed");
            }

            // Missing GitHub App -> 409 github.app_missing.
            let (st_code, body) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof/cleanup",
                Some(json!({ "operation_id": INCIDENT_OPERATION_ID })),
            )
            .await;
            assert_eq!(st_code, StatusCode::CONFLICT, "{body}");
            assert_eq!(body["error"]["code"], "github.app_missing");

            // Wrong GitHub App ID -> 409 scaleset.not_authorized.
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID + 1).await;
            let (st_code, body) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof/cleanup",
                Some(json!({ "operation_id": INCIDENT_OPERATION_ID })),
            )
            .await;
            assert_eq!(st_code, StatusCode::CONFLICT, "{body}");
            assert_eq!(body["error"]["code"], "scaleset.not_authorized");

            // Switch to pinned App ID 5011494: unknown UUID -> 404 not_found.
            db::github::delete_app().await.unwrap();
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;
            let (st_code, body) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof/cleanup",
                Some(json!({ "operation_id": INCIDENT_OPERATION_ID })),
            )
            .await;
            assert_eq!(st_code, StatusCode::NOT_FOUND, "{body}");
            assert_eq!(body["error"]["code"], "not_found");

            // Non-scaleset Operation -> 409 scaleset.cleanup_ineligible.
            let other_op = crate::operations::record(
                PRIVATE_PROOF_NODE,
                orbit_hub_core::operations::kind::ACTION,
                json!({}),
            )
            .await
            .unwrap();
            let (st_code, body) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof/cleanup",
                Some(json!({ "operation_id": other_op.id.to_string() })),
            )
            .await;
            assert_eq!(st_code, StatusCode::CONFLICT, "{body}");
            assert_eq!(body["error"]["code"], "scaleset.cleanup_ineligible");

            // Seed eligible incident proof, then mutate each guard invariant in SQLite and verify
            // every single one is refused with 409 scaleset.cleanup_ineligible and zero GitHub calls.
            let session_id = Uuid::new_v4().to_string();
            seed_incident_quarantined_proof(incident_id, "proof-ineligible", 1, &session_id).await;

            let guard_mutations: [(&str, &str, &str); 14] = [
                (
                    "running_status",
                    "UPDATE operations SET status = 'running' WHERE id = ?1",
                    "UPDATE operations SET status = 'failed' WHERE id = ?1",
                ),
                (
                    "succeeded_status",
                    "UPDATE operations SET status = 'succeeded' WHERE id = ?1",
                    "UPDATE operations SET status = 'failed' WHERE id = ?1",
                ),
                (
                    "public_repo",
                    "UPDATE ci_scaleset_proofs SET repository = 'hardimpactdev/orbit', repository_id = 1486801149 WHERE operation_id = ?1",
                    "UPDATE ci_scaleset_proofs SET repository = 'hardimpactdev/orbit-ci-sabre-proof-20261215', repository_id = 1498393018 WHERE operation_id = ?1",
                ),
                (
                    "wrong_owner_name",
                    "UPDATE ci_scaleset_proofs SET owner_name = 'orbit-hub-other' WHERE operation_id = ?1",
                    "UPDATE ci_scaleset_proofs SET owner_name = 'orbit-hub-proof-ineligible' WHERE operation_id = ?1",
                ),
                (
                    "former_owner_name",
                    "UPDATE ci_scaleset_proofs SET owner_name = 'orbit-gateway-proof-ineligible' WHERE operation_id = ?1",
                    "UPDATE ci_scaleset_proofs SET owner_name = 'orbit-hub-proof-ineligible' WHERE operation_id = ?1",
                ),
                (
                    "missing_scale_set_id",
                    "UPDATE ci_scaleset_proofs SET scale_set_id = NULL WHERE operation_id = ?1",
                    "UPDATE ci_scaleset_proofs SET scale_set_id = 1 WHERE operation_id = ?1",
                ),
                (
                    "invalid_session_id",
                    "UPDATE ci_scaleset_proofs SET session_id = 'not-a-uuid' WHERE operation_id = ?1",
                    "UPDATE ci_scaleset_proofs SET session_id = '11111111-1111-4111-8111-111111111111' WHERE operation_id = ?1",
                ),
                (
                    "has_runner_request_id",
                    "UPDATE ci_scaleset_proofs SET runner_request_id = 42 WHERE operation_id = ?1",
                    "UPDATE ci_scaleset_proofs SET runner_request_id = NULL WHERE operation_id = ?1",
                ),
                (
                    "has_runner_name",
                    "UPDATE ci_scaleset_proofs SET runner_name = 'orbit-ci-runner-abc' WHERE operation_id = ?1",
                    "UPDATE ci_scaleset_proofs SET runner_name = NULL WHERE operation_id = ?1",
                ),
                (
                    "has_container_name",
                    "UPDATE ci_scaleset_proofs SET container_name = 'orbit-ci-abc' WHERE operation_id = ?1",
                    "UPDATE ci_scaleset_proofs SET container_name = NULL WHERE operation_id = ?1",
                ),
                (
                    "has_runner_id",
                    "UPDATE ci_scaleset_proofs SET runner_id = 500 WHERE operation_id = ?1",
                    "UPDATE ci_scaleset_proofs SET runner_id = NULL WHERE operation_id = ?1",
                ),
                (
                    "has_order_id",
                    "UPDATE ci_scaleset_proofs SET order_id = 'order-1' WHERE operation_id = ?1",
                    "UPDATE ci_scaleset_proofs SET order_id = NULL WHERE operation_id = ?1",
                ),
                (
                    "agent_not_verified",
                    "UPDATE ci_scaleset_proofs SET agent_cleanup_verified = 0 WHERE operation_id = ?1",
                    "UPDATE ci_scaleset_proofs SET agent_cleanup_verified = 1 WHERE operation_id = ?1",
                ),
                (
                    "hub_already_verified_while_quarantined",
                    "UPDATE ci_scaleset_proofs SET hub_cleanup_verified = 1 WHERE operation_id = ?1",
                    "UPDATE ci_scaleset_proofs SET hub_cleanup_verified = 0 WHERE operation_id = ?1",
                ),
            ];

            let ops_before = operation_count().await;
            for (label, mutate_sql, restore_sql) in guard_mutations {
                db::sql(mutate_sql)
                    .unwrap()
                    .bind(INCIDENT_OPERATION_ID)
                    .update()
                    .await
                    .unwrap();
                let (st_code, body) = call(
                    &s,
                    Method::POST,
                    "/api/v1/ci/scaleset/proof/cleanup",
                    Some(json!({ "operation_id": INCIDENT_OPERATION_ID })),
                )
                .await;
                assert_eq!(st_code, StatusCode::CONFLICT, "{label}: {body}");
                assert_eq!(body["error"]["code"], "scaleset.cleanup_ineligible", "{label}");
                db::sql(restore_sql)
                    .unwrap()
                    .bind(INCIDENT_OPERATION_ID)
                    .update()
                    .await
                    .unwrap();
            }
            assert_eq!(operation_count().await, ops_before);
            assert_eq!(gh.state.lock().unwrap().repo_installation_calls, 0);
        })
        .await;
    }

    // 2. Live private repo became public during recovery auth -> fails closed & preserves quarantine.
    {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        {
            let mut st = gh.state.lock().unwrap();
            st.private_repo_response["private"] = json!(false);
            st.private_repo_response["visibility"] = json!("public");
        }
        let session_id = Uuid::new_v4().to_string();
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;
            seed_incident_quarantined_proof(incident_id, "proof-public-flip", 1, &session_id).await;
            let rec_before = sdb::get(incident_id).await.unwrap().unwrap();

            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof/cleanup",
                Some(json!({ "operation_id": INCIDENT_OPERATION_ID })),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let cleanup_op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let settled = finished(&s, &cleanup_op_id).await;
            assert_eq!(settled["status"], "failed", "{settled}");
            assert_eq!(settled["error_code"], "scaleset.not_authorized");
            assert_eq!(sdb::get(incident_id).await.unwrap().unwrap(), rec_before);
            assert!(gh.state.lock().unwrap().delete_scale_set_calls.is_empty());
        })
        .await;
    }

    // 3. Concurrency lock-out, Idempotency-Key replay & conflict, and mid-flight DB drift guard.
    {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        let entered = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let session_id = Uuid::new_v4().to_string();
        {
            let mut st = gh.state.lock().unwrap();
            st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
            st.pause_get_by_id = Some((Arc::clone(&entered), Arc::clone(&resume)));
        }
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;
            seed_incident_quarantined_proof(incident_id, "proof-lock-idem", 1, &session_id).await;
            // A proof this Hub admitted itself names its session `orbit-hub-<run_id>`; the seeded one is older.
            db::sql("UPDATE ci_scaleset_proofs SET owner_name = 'orbit-hub-proof-lock-idem' WHERE operation_id = ?1")
                .unwrap()
                .bind(incident_id.to_string())
                .update()
                .await
                .unwrap();

            let res1 = s
                .app
                .post("/api/v1/ci/scaleset/proof/cleanup")
                .header("Idempotency-Key", "cleanup-idem-key-1")
                .json(json!({ "operation_id": INCIDENT_OPERATION_ID }))
                .await;
            assert_eq!(res1.status(), StatusCode::ACCEPTED, "{}", res1.text());
            let body1: Value = serde_json::from_str(&res1.text()).unwrap();
            let cleanup_op_id = body1["data"]["id"].as_str().unwrap().to_owned();

            tokio::time::timeout(Duration::from_secs(5), entered.notified())
                .await
                .expect("cleanup entered GET by ID");

            // Same Idempotency-Key + same body replays the same Operation.
            let replay = s
                .app
                .post("/api/v1/ci/scaleset/proof/cleanup")
                .header("Idempotency-Key", "cleanup-idem-key-1")
                .json(json!({ "operation_id": INCIDENT_OPERATION_ID }))
                .await;
            assert_eq!(replay.status(), StatusCode::ACCEPTED, "{}", replay.text());
            let replay_body: Value = serde_json::from_str(&replay.text()).unwrap();
            assert_eq!(replay_body["data"]["id"], cleanup_op_id);

            // Same Idempotency-Key + different operation_id -> 409 operation.idempotency_conflict.
            let conflict = s
                .app
                .post("/api/v1/ci/scaleset/proof/cleanup")
                .header("Idempotency-Key", "cleanup-idem-key-1")
                .json(json!({ "operation_id": Uuid::new_v4().to_string() }))
                .await;
            assert_eq!(conflict.status(), StatusCode::CONFLICT, "{}", conflict.text());
            let conflict_body: Value = serde_json::from_str(&conflict.text()).unwrap();
            assert_eq!(
                conflict_body["error"]["code"],
                "operation.idempotency_conflict"
            );

            // Concurrent cleanup without key -> 409 ci.scaleset_busy.
            let (busy_cleanup_status, busy_cleanup_body) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof/cleanup",
                Some(json!({ "operation_id": INCIDENT_OPERATION_ID })),
            )
            .await;
            assert_eq!(busy_cleanup_status, StatusCode::CONFLICT, "{busy_cleanup_body}");
            assert_eq!(busy_cleanup_body["error"]["code"], "ci.scaleset_busy");

            // Concurrent proof admission while cleanup runs -> 409 ci.scaleset_busy.
            let (busy_proof_status, busy_proof_body) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_private_proof_body()),
            )
            .await;
            assert_eq!(busy_proof_status, StatusCode::CONFLICT, "{busy_proof_body}");
            assert_eq!(busy_proof_body["error"]["code"], "ci.scaleset_busy");

            // Simulate unexpected DB drift on the quarantined proof row mid-flight: conditional
            // release MUST fail closed and preserve quarantine!
            db::sql(
                "UPDATE ci_scaleset_proofs SET quarantine_reason = 'changed mid-flight' WHERE operation_id = ?1",
            )
            .unwrap()
            .bind(INCIDENT_OPERATION_ID)
            .update()
            .await
            .unwrap();
            resume.notify_waiters();

            let settled = finished(&s, &cleanup_op_id).await;
            assert_eq!(settled["status"], "failed", "{settled}");
            assert_eq!(settled["error_code"], "scaleset.quarantined");
            let rec = sdb::get(incident_id).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Quarantined);
            assert!(!rec.hub_cleanup_verified);
        })
        .await;
    }

    // 4. Hub startup / interruption while `ci.scaleset_proof_cleanup` was running marks the
    //    cleanup Operation failed (`operation.interrupted`), leaves original failed proof and
    //    quarantine intact, and allows a clean retry afterwards.
    {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        let session_id = Uuid::new_v4().to_string();
        gh.state.lock().unwrap().get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;
            let orig_before = seed_incident_quarantined_proof(
                incident_id,
                "proof-interrupted-cleanup",
                1,
                &session_id,
            )
            .await;

            // Simulate an in-flight `ci.scaleset_proof_cleanup` cut off by Hub restart.
            let interrupted_cleanup = crate::operations::record(
                PRIVATE_PROOF_NODE,
                orbit_hub_core::operations::kinds::CI_SCALESET_PROOF_CLEANUP,
                json!({
                    "operation_id": INCIDENT_OPERATION_ID,
                    "target_operation_id": INCIDENT_OPERATION_ID,
                    "node": PRIVATE_PROOF_NODE,
                }),
            )
            .await
            .unwrap();

            crate::operations::resume(&s).await.unwrap();

            let settled = db::get_operation(interrupted_cleanup.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(settled.status, db::Status::Failed);
            assert_eq!(settled.error_code.as_deref(), Some("operation.interrupted"));

            // Original proof and quarantine MUST remain intact.
            let orig_after = db::get_operation(incident_id).await.unwrap().unwrap();
            assert_original_failed_op_unchanged(&orig_before, &orig_after);
            let rec = sdb::get(incident_id).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Quarantined);
            assert!(!rec.hub_cleanup_verified);

            // Clean caller retry succeeds and releases quarantine.
            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof/cleanup",
                Some(json!({ "operation_id": INCIDENT_OPERATION_ID })),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let retry_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let retry_settled = finished(&s, &retry_id).await;
            assert_eq!(retry_settled["status"], "succeeded", "{retry_settled}");
            assert_eq!(
                sdb::get(incident_id).await.unwrap().unwrap().phase,
                Phase::Cleaned
            );
        })
        .await;
    }
}

#[tokio::test]
async fn normal_private_proof_cleanup_protects_204_and_public_proof_keeps_fail_closed_204() {
    // 1. Future private proof normal cleanup: post-delete GET by ID returns HTTP 204, and strict
    //    200 ListRunnerScaleSets + exact-name GetRunnerScaleSet agree on absence -> marks `cleaned`.
    {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        {
            let mut st = gh.state.lock().unwrap();
            st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
            st.run_response["actor"]["login"] = json!("untrusted-writer");
            st.enqueue_message(private_job_available_message(1));
        }
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;
            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_private_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "failed", "{op}");
            assert_eq!(op["error_code"], "scaleset.correlation_mismatch");
            let rec = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Cleaned);
            assert!(rec.hub_cleanup_verified);
            assert!(rec.agent_cleanup_verified);
            let st = gh.state.lock().unwrap();
            assert_eq!(st.list_group_only_calls, 1);
            assert!(st.list_by_name_calls >= 2); // pre-create check + post-delete 204 cross-check
        })
        .await;
    }

    // 2. Future private proof normal cleanup: post-delete GET by ID returns HTTP 204, but listing
    //    indicates pagination -> fails closed into `quarantined` with `"post-delete"` diagnostic.
    {
        let gh = SyntheticGitHub::start();
        configure_private_mock(&gh);
        {
            let mut st = gh.state.lock().unwrap();
            st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
            st.list_group_only_override = Some(MockListOverride {
                status: StatusCode::OK,
                headers: vec![("x-ms-continuationtoken".into(), "page-2".into())],
                raw_body: r#"{"count":0,"value":[]}"#.into(),
            });
            st.run_response["actor"]["login"] = json!("untrusted-writer");
            st.enqueue_message(private_job_available_message(1));
        }
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_sabre_and_private_app(&s, PRIVATE_PROOF_APP_ID).await;
            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_private_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "failed", "{op}");
            assert_eq!(op["error_code"], "scaleset.correlation_mismatch");
            let rec = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Quarantined);
            assert!(!rec.hub_cleanup_verified);
            assert!(
                rec.quarantine_reason
                    .as_deref()
                    .unwrap_or_default()
                    .contains("post-delete get runner scale set"),
                "{:?}",
                rec.quarantine_reason
            );
        })
        .await;
    }

    // 3. Public organization proof preserves fail-closed HTTP 204 behavior (does NOT cross-check
    //    or treat 204 as absent) and emits `"post-delete"` diagnostic.
    {
        let gh = SyntheticGitHub::start();
        {
            let mut st = gh.state.lock().unwrap();
            st.get_scale_set_by_id_mode = GetByIdMode::Return204WhenAbsent;
            st.run_response["head_sha"] = json!("0000000000000000000000000000000000000000");
            st.enqueue_message(job_available_message(1, SCALE_SET_NAME));
        }
        let (_fake, _tmp, target) = setup_fake_incus(0);
        let app = build_app(&gh, target, false);
        app.scope(async || {
            let s = state(&app).await;
            seed_fleet_and_app(&s, true).await;
            let (status, reply) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/proof",
                Some(valid_proof_body()),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let op_id = reply["data"]["id"].as_str().unwrap().to_owned();
            let op = finished(&s, &op_id).await;
            assert_eq!(op["status"], "failed", "{op}");
            assert_eq!(op["error_code"], "scaleset.correlation_mismatch");
            let rec = sdb::get(op_id.parse().unwrap()).await.unwrap().unwrap();
            assert_eq!(rec.phase, Phase::Quarantined);
            assert!(!rec.hub_cleanup_verified);
            assert!(
                rec.quarantine_reason
                    .as_deref()
                    .unwrap_or_default()
                    .contains("post-delete get runner scale set 100 failed (HTTP 204)"),
                "{:?}",
                rec.quarantine_reason
            );
            assert_eq!(
                gh.state.lock().unwrap().list_group_only_calls,
                0,
                "public org proof must NOT use group-only 204 cross-check"
            );
        })
        .await;
    }
}
