//! Hermetic end-to-end integration tests for opt-in private native macOS GitHub Actions Scale
//! Set execution (`POST /api/v1/ci/scaleset/macos-native`).
//!
//! Exercises the real Hub HTTP route, explicit opt-in & private repository allowlist enforcement,
//! SQLite + reactive watch host-wide 2-slot cap across projects, repo-only GitHub App auth and
//! live private visibility checks, shared per-repo Scale Set session multiplexing, sealed
//! `RunAssignment::MacosNative` dispatch (zero Incus metadata), independent cancellation,
//! untrusted job denials, lost/unverified cleanup slot quarantine, and durable Hub restart
//! recovery against an in-process synthetic GitHub + Actions Scale Set server.

use std::collections::{BTreeMap, VecDeque};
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
use orbit_gateway_core::db::scaleset_macos::{
    self as mdb, AssignmentPhase, NewAssignmentRecord, NewSetRecord, SetPhase,
};
use orbit_gateway_core::scaleset_macos::{
    FORBIDDEN_PUBLIC_REPOSITORY, FORBIDDEN_PUBLIC_REPOSITORY_ID, FORBIDDEN_SABRE_REPOSITORY,
    FORBIDDEN_SABRE_REPOSITORY_ID, FORBIDDEN_SABRE_SCALE_SET_NAME, MACOS_NATIVE_APPROVED_APP_ID,
    MACOS_NATIVE_APPROVED_INSTALLATION_ID, MACOS_NATIVE_APPROVED_ORGANIZATION,
    MACOS_NATIVE_APPROVED_ORGANIZATION_ID, MACOS_NATIVE_EVENT, MACOS_NATIVE_NODE,
    MacosNativeAllowlistEntry, MacosNativePolicy,
};
use orbit_proto::action;
use orbit_proto::rpc::{Call as _, CancelOrder, CancelOrderReply};
use orbit_proto::scaleset::{
    CleanupAttestation, CleanupDisposition, MacosCleanupEvidence, MacosRunResult, RunAssignment,
    RunOutcome,
};
use serde_json::{Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

use crate::api::resource_tests::instance_environment::logs;
use crate::api::tests::{
    GatewayRequests, TestState, assert_operations_hold_none_of, call, operation_count,
    record_serving, state,
};
use crate::bus;
use crate::db;
use orbit_gateway_test_support::github::TEST_KEY;

const REPO_A_NAME: &str = "orbit-ci-nick-proof";
const REPO_A_FULL: &str = "hardimpactdev/orbit-ci-nick-proof";
const REPO_A_ID: i64 = 1_500_000_001;
const REPO_A_LABEL: &str = "orbit-ci-nick-macos-proof";
const REPO_A_WORKFLOW: &str = ".github/workflows/orbit-nick-macos-proof.yml";
const REPO_A_REF: &str = "refs/heads/main";
const REPO_A_SHA: &str = "1111111111111111111111111111111111111111";

const REPO_B_NAME: &str = "orbit-ci-nick-beta";
const REPO_B_FULL: &str = "hardimpactdev/orbit-ci-nick-beta";
const REPO_B_ID: i64 = 1_500_000_002;
const REPO_B_LABEL: &str = "orbit-ci-nick-macos-beta";
const REPO_B_WORKFLOW: &str = ".github/workflows/beta-macos.yml";
const REPO_B_REF: &str = "refs/heads/main";
const REPO_B_SHA: &str = "2222222222222222222222222222222222222222";

const CANARY_REPO_ADMIN_TOKEN: &str = "ghs_macos_repo_admin_secret_canary_3311";
const CANARY_ACTIONS_READ_TOKEN: &str = "ghs_macos_repo_read_secret_canary_4422";
const CANARY_REPO_REG_TOKEN: &str = "A_MACOS_REPO_REG_TOKEN_CANARY_5533";
const CANARY_ADMIN_SIG: &str = "macos_actions_admin_jwt_secret_canary_6644";
const CANARY_QUEUE_TOKEN: &str = "macos_actions_queue_session_secret_canary_7755";
const CANARY_JIT_PREFIX: &str = "eyJ1cmwiOiJodHRwczovL3BpcGVsaW5lcy5hY3Rpb25zLmdpdGh1YnVzZXJjb250ZW50LmNvbSIsInRva2VuIjoibWFjb3Nfaml0X2NhbmFyeV8";

fn all_canaries() -> [&'static str; 7] {
    [
        "BEGIN RSA PRIVATE KEY",
        CANARY_REPO_ADMIN_TOKEN,
        CANARY_ACTIONS_READ_TOKEN,
        CANARY_REPO_REG_TOKEN,
        CANARY_ADMIN_SIG,
        CANARY_QUEUE_TOKEN,
        CANARY_JIT_PREFIX,
    ]
}

fn assert_no_canaries(where_: &str, text: &str) {
    for secret in all_canaries() {
        assert!(
            !text.contains(secret),
            "secret canary leaked into {where_}: {secret}"
        );
    }
}

fn make_admin_jwt(exp_offset_secs: i64) -> String {
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let exp = Utc::now().timestamp() + exp_offset_secs;
    let payload = URL_SAFE_NO_PAD.encode(json!({"exp": exp, "iss": "actions"}).to_string());
    format!("{header}.{payload}.{CANARY_ADMIN_SIG}")
}

fn repo_a_entry() -> MacosNativeAllowlistEntry {
    MacosNativeAllowlistEntry {
        organization: MACOS_NATIVE_APPROVED_ORGANIZATION.to_owned(),
        organization_id: MACOS_NATIVE_APPROVED_ORGANIZATION_ID,
        installation_id: MACOS_NATIVE_APPROVED_INSTALLATION_ID,
        repository: REPO_A_FULL.to_owned(),
        repository_id: REPO_A_ID,
        scale_set_name: REPO_A_LABEL.to_owned(),
        workflow_path: REPO_A_WORKFLOW.to_owned(),
        git_ref: REPO_A_REF.to_owned(),
        head_sha: REPO_A_SHA.to_owned(),
        allowed_actors: vec!["nckrtl".to_owned()],
        allowed_job_names: vec![
            "macos-swift-a".to_owned(),
            "macos-swift-b".to_owned(),
            "macos-swift-c".to_owned(),
            "macos-swift-d".to_owned(),
        ],
    }
}

fn repo_b_entry() -> MacosNativeAllowlistEntry {
    MacosNativeAllowlistEntry {
        organization: MACOS_NATIVE_APPROVED_ORGANIZATION.to_owned(),
        organization_id: MACOS_NATIVE_APPROVED_ORGANIZATION_ID,
        installation_id: MACOS_NATIVE_APPROVED_INSTALLATION_ID,
        repository: REPO_B_FULL.to_owned(),
        repository_id: REPO_B_ID,
        scale_set_name: REPO_B_LABEL.to_owned(),
        workflow_path: REPO_B_WORKFLOW.to_owned(),
        git_ref: REPO_B_REF.to_owned(),
        head_sha: REPO_B_SHA.to_owned(),
        allowed_actors: vec!["nckrtl".to_owned()],
        allowed_job_names: vec!["beta-swift-1".to_owned()],
    }
}

fn policy_single_repo() -> MacosNativePolicy {
    MacosNativePolicy::try_enabled(vec![repo_a_entry()]).unwrap()
}

fn policy_two_repos() -> MacosNativePolicy {
    MacosNativePolicy::try_enabled(vec![repo_a_entry(), repo_b_entry()]).unwrap()
}

#[derive(Debug, Clone)]
struct MockScaleSet {
    id: i64,
    repo: String,
    name: String,
    runner_group_id: i64,
    deleted: bool,
}

#[derive(Debug, Clone)]
struct MockSession {
    scale_set_id: i64,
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

#[derive(Debug)]
struct MockRepoData {
    id: i64,
    name: String,
    full_name: String,
    private: bool,
    visibility: String,
    runs: BTreeMap<(i64, u32), Value>,
    jobs: BTreeMap<(i64, u32), Vec<Value>>,
    /// Optional visibility override triggered after N live `GET /repos/{owner}/{repo}` calls.
    flip_public_after_metadata_calls: Option<usize>,
    metadata_calls: usize,
}

impl MockRepoData {
    fn new(id: i64, name: &str) -> Self {
        Self {
            id,
            name: name.to_owned(),
            full_name: format!("{MACOS_NATIVE_APPROVED_ORGANIZATION}/{name}"),
            private: true,
            visibility: "private".to_owned(),
            runs: BTreeMap::new(),
            jobs: BTreeMap::new(),
            flip_public_after_metadata_calls: None,
            metadata_calls: 0,
        }
    }

    fn repo_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "full_name": self.full_name,
            "private": self.private,
            "visibility": self.visibility,
            "archived": false,
            "disabled": false,
            "owner": {
                "id": MACOS_NATIVE_APPROVED_ORGANIZATION_ID,
                "login": MACOS_NATIVE_APPROVED_ORGANIZATION,
                "type": "Organization"
            }
        })
    }

    fn add_run(&mut self, run_id: i64, attempt: u32, workflow_path: &str, head_sha: &str) {
        self.runs.insert(
            (run_id, attempt),
            json!({
                "id": run_id,
                "run_attempt": attempt,
                "event": MACOS_NATIVE_EVENT,
                "actor": { "login": "nckrtl" },
                "triggering_actor": { "login": "nckrtl" },
                "path": workflow_path,
                "head_branch": "main",
                "head_sha": head_sha,
                "repository": self.repo_json(),
                "head_repository": self.repo_json(),
            }),
        );
    }

    fn add_job(
        &mut self,
        run_id: i64,
        attempt: u32,
        head_sha: &str,
        job_id: i64,
        job_name: &str,
        label: &str,
    ) {
        self.jobs.entry((run_id, attempt)).or_default().push(json!({
            "id": job_id,
            "run_id": run_id,
            "run_attempt": attempt,
            "head_sha": head_sha,
            "name": job_name,
            "status": "queued",
            "conclusion": null,
            "runner_id": null,
            "runner_name": null,
            "labels": [label],
        }));
    }

    fn mark_job_completed(
        &mut self,
        run_id: i64,
        attempt: u32,
        job_id: i64,
        runner_id: i64,
        runner_name: &str,
        conclusion: &str,
    ) {
        if let Some(list) = self.jobs.get_mut(&(run_id, attempt)) {
            for job in list.iter_mut() {
                if job["id"].as_i64() == Some(job_id) {
                    job["status"] = json!("completed");
                    job["conclusion"] = json!(conclusion);
                    job["runner_id"] = json!(runner_id);
                    job["runner_name"] = json!(runner_name);
                }
            }
        }
    }
}

#[derive(Debug)]
struct MockGitHubState {
    base_url: String,
    admin_jwt: String,
    repos: BTreeMap<String, MockRepoData>,
    next_scale_set_id: i64,
    next_runner_id: i64,
    scale_sets: BTreeMap<i64, MockScaleSet>,
    sessions: BTreeMap<String, MockSession>,
    runners: BTreeMap<i64, MockRunner>,
    /// Queue messages keyed by `scale_set_id`.
    messages_by_set: BTreeMap<i64, VecDeque<Value>>,
    /// Queue messages to enqueue automatically as soon as a scale set with `name` is created.
    initial_messages_by_label: BTreeMap<String, VecDeque<Value>>,
    deleted_messages: Vec<i64>,
    acquired_jobs: Vec<(i64, i64)>,
    jit_configs_minted: usize,
    removed_runners: Vec<i64>,
    org_installation_calls: usize,
    org_reg_token_calls: usize,
    repo_reg_token_calls: usize,
    max_capacities_seen: Vec<u32>,
    session_created: Arc<Notify>,
    message_ready: Arc<Notify>,
}

impl MockGitHubState {
    fn new() -> Self {
        let mut repos = BTreeMap::new();
        repos.insert(
            REPO_A_NAME.to_owned(),
            MockRepoData::new(REPO_A_ID, REPO_A_NAME),
        );
        repos.insert(
            REPO_B_NAME.to_owned(),
            MockRepoData::new(REPO_B_ID, REPO_B_NAME),
        );
        Self {
            base_url: String::new(),
            admin_jwt: make_admin_jwt(1800),
            repos,
            next_scale_set_id: 200,
            next_runner_id: 7000,
            scale_sets: BTreeMap::new(),
            sessions: BTreeMap::new(),
            runners: BTreeMap::new(),
            messages_by_set: BTreeMap::new(),
            initial_messages_by_label: BTreeMap::new(),
            deleted_messages: Vec::new(),
            acquired_jobs: Vec::new(),
            jit_configs_minted: 0,
            removed_runners: Vec::new(),
            org_installation_calls: 0,
            org_reg_token_calls: 0,
            repo_reg_token_calls: 0,
            max_capacities_seen: Vec::new(),
            session_created: Arc::new(Notify::new()),
            message_ready: Arc::new(Notify::new()),
        }
    }

    fn enqueue_for_label(&mut self, label: &str, msg: Value) {
        if let Some(ss) = self
            .scale_sets
            .values()
            .find(|ss| !ss.deleted && ss.name == label)
        {
            self.messages_by_set
                .entry(ss.id)
                .or_default()
                .push_back(msg);
            self.message_ready.notify_waiters();
        } else {
            self.initial_messages_by_label
                .entry(label.to_owned())
                .or_default()
                .push_back(msg);
        }
    }

    fn has_valid_session_token(&self, set_id: i64, token: &str) -> bool {
        self.sessions
            .values()
            .any(|s| !s.deleted && s.scale_set_id == set_id && s.active_token == token)
    }
}

struct SyntheticGitHub {
    base_url: String,
    state: Arc<Mutex<MockGitHubState>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for SyntheticGitHub {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl SyntheticGitHub {
    fn start() -> Self {
        let state = Arc::new(Mutex::new(MockGitHubState::new()));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        state.lock().unwrap().base_url = base_url.clone();

        let router = Router::new()
            .route("/orgs/{org}/installation", get(gh_org_installation))
            .route(
                "/orgs/{org}/actions/runners/registration-token",
                post(gh_org_reg_token),
            )
            .route(
                "/repos/{owner}/{repo}/installation",
                get(gh_repo_installation),
            )
            .route("/repos/{owner}/{repo}", get(gh_repo_metadata))
            .route(
                "/app/installations/{id}/access_tokens",
                post(gh_access_tokens),
            )
            .route(
                "/repos/{owner}/{repo}/actions/runners/registration-token",
                post(gh_repo_reg_token),
            )
            .route("/actions/runner-registration", post(gh_runner_registration))
            .route(
                "/repos/{owner}/{repo}/actions/runs/{run_id}/attempts/{attempt}",
                get(gh_workflow_run),
            )
            .route(
                "/repos/{owner}/{repo}/actions/runs/{run_id}/attempts/{attempt}/jobs",
                get(gh_workflow_jobs),
            )
            .route(
                "/actions/{repo}/_apis/runtime/runnerscalesets",
                get(ss_list).post(ss_create),
            )
            .route(
                "/actions/{repo}/_apis/runtime/runnerscalesets/{id}",
                get(ss_get_by_id).delete(ss_delete),
            )
            .route(
                "/actions/{repo}/_apis/runtime/runnerscalesets/{id}/sessions",
                post(ss_create_session),
            )
            .route(
                "/actions/{repo}/_apis/runtime/runnerscalesets/{id}/sessions/{sid}",
                patch(ss_refresh_session).delete(ss_delete_session),
            )
            .route(
                "/actions/{repo}/_apis/runtime/runnerscalesets/{id}/acquirejobs",
                post(ss_acquire_jobs),
            )
            .route(
                "/actions/{repo}/_apis/runtime/runnerscalesets/{id}/generatejitconfig",
                post(ss_generate_jit),
            )
            .route(
                "/actions/{repo}/_apis/distributedtask/pools/0/agents",
                get(ss_get_runner_by_name),
            )
            .route(
                "/actions/{repo}/_apis/distributedtask/pools/0/agents/{runner_id}",
                get(ss_get_runner).delete(ss_remove_runner),
            )
            .route("/queue/{set_id}/messages", get(ss_get_message))
            .route(
                "/queue/{set_id}/messages/{msg_id}",
                delete(ss_delete_message),
            )
            .with_state(Arc::clone(&state));

        listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Self {
            base_url,
            state,
            handle,
        }
    }
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
}

async fn gh_org_installation(State(st): State<Arc<Mutex<MockGitHubState>>>) -> impl IntoResponse {
    st.lock().unwrap().org_installation_calls += 1;
    (
        StatusCode::FORBIDDEN,
        Json(json!({"message": "org auth forbidden for macos_native"})),
    )
}

async fn gh_org_reg_token(State(st): State<Arc<Mutex<MockGitHubState>>>) -> impl IntoResponse {
    st.lock().unwrap().org_reg_token_calls += 1;
    (
        StatusCode::FORBIDDEN,
        Json(json!({"message": "org reg token forbidden for macos_native"})),
    )
}

async fn gh_repo_installation(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    Path((owner, repo)): Path<(String, String)>,
) -> impl IntoResponse {
    let st = st.lock().unwrap();
    if !owner.eq_ignore_ascii_case(MACOS_NATIVE_APPROVED_ORGANIZATION)
        || !st.repos.contains_key(&repo)
    {
        return (StatusCode::NOT_FOUND, Json(json!({"message": "not found"}))).into_response();
    }
    Json(json!({
        "id": MACOS_NATIVE_APPROVED_INSTALLATION_ID,
        "app_id": MACOS_NATIVE_APPROVED_APP_ID,
        "account": {
            "id": MACOS_NATIVE_APPROVED_ORGANIZATION_ID,
            "login": MACOS_NATIVE_APPROVED_ORGANIZATION,
            "type": "Organization"
        },
        "suspended_at": null,
        "permissions": {
            "administration": "write",
            "actions": "read"
        }
    }))
    .into_response()
}

async fn gh_repo_metadata(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    Path((_owner, repo)): Path<(String, String)>,
) -> impl IntoResponse {
    let mut st = st.lock().unwrap();
    let Some(r) = st.repos.get_mut(&repo) else {
        return (StatusCode::NOT_FOUND, Json(json!({"message": "not found"}))).into_response();
    };
    r.metadata_calls += 1;
    if let Some(after) = r.flip_public_after_metadata_calls
        && r.metadata_calls >= after
    {
        r.private = false;
        r.visibility = "public".to_owned();
    }
    Json(r.repo_json()).into_response()
}

async fn gh_access_tokens(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    Path(id): Path<i64>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let st = st.lock().unwrap();
    if id != MACOS_NATIVE_APPROVED_INSTALLATION_ID {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"message": "bad installation"})),
        )
            .into_response();
    }
    let repo_ids = body["repository_ids"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if repo_ids.len() != 1 {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"message": "expected single repository_ids"})),
        )
            .into_response();
    }
    let repo_id = repo_ids[0].as_i64().unwrap_or(0);
    let Some(repo) = st.repos.values().find(|r| r.id == repo_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"message": "repo not found"})),
        )
            .into_response();
    };
    let perms = body["permissions"].clone();
    let token = if perms.get("administration").is_some() {
        CANARY_REPO_ADMIN_TOKEN
    } else {
        CANARY_ACTIONS_READ_TOKEN
    };
    let expires_at = (Utc::now() + TimeDelta::minutes(55)).to_rfc3339();
    (
        StatusCode::CREATED,
        Json(json!({
            "token": token,
            "expires_at": expires_at,
            "permissions": perms,
            "repository_selection": "selected",
            "repositories": [repo.repo_json()],
        })),
    )
        .into_response()
}

async fn gh_repo_reg_token(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    headers: HeaderMap,
    Path((_owner, repo)): Path<(String, String)>,
) -> impl IntoResponse {
    if bearer(&headers) != Some(CANARY_REPO_ADMIN_TOKEN) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"message": "bad token"})),
        )
            .into_response();
    }
    let mut st = st.lock().unwrap();
    if !st.repos.contains_key(&repo) {
        return (StatusCode::NOT_FOUND, Json(json!({"message": "not found"}))).into_response();
    }
    st.repo_reg_token_calls += 1;
    let expires_at = (Utc::now() + TimeDelta::minutes(55)).to_rfc3339();
    (
        StatusCode::CREATED,
        Json(json!({
            "token": CANARY_REPO_REG_TOKEN,
            "expires_at": expires_at,
        })),
    )
        .into_response()
}

async fn gh_runner_registration(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let expected = format!("RemoteAuth {CANARY_REPO_REG_TOKEN}");
    let auth = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok());
    if auth != Some(expected.as_str()) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"message": "bad RemoteAuth"})),
        )
            .into_response();
    }
    let url = body["url"].as_str().unwrap_or_default();
    let repo_name = url.rsplit('/').next().unwrap_or_default().to_owned();
    let st = st.lock().unwrap();
    if !st.repos.contains_key(&repo_name) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"message": "unknown repo url"})),
        )
            .into_response();
    }
    Json(json!({
        "url": format!("{}/actions/{repo_name}", st.base_url),
        "token": st.admin_jwt,
        "token_schema": "OAuthAccessToken",
    }))
    .into_response()
}

async fn gh_workflow_run(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    headers: HeaderMap,
    Path((_owner, repo, run_id, attempt)): Path<(String, String, i64, u32)>,
) -> impl IntoResponse {
    if bearer(&headers) != Some(CANARY_ACTIONS_READ_TOKEN) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"message": "bad read token"})),
        )
            .into_response();
    }
    let st = st.lock().unwrap();
    let Some(run) = st
        .repos
        .get(&repo)
        .and_then(|r| r.runs.get(&(run_id, attempt)))
        .cloned()
    else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"message": "run not found"})),
        )
            .into_response();
    };
    Json(run).into_response()
}

async fn gh_workflow_jobs(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    headers: HeaderMap,
    Path((_owner, repo, run_id, attempt)): Path<(String, String, i64, u32)>,
) -> impl IntoResponse {
    if bearer(&headers) != Some(CANARY_ACTIONS_READ_TOKEN) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"message": "bad read token"})),
        )
            .into_response();
    }
    let st = st.lock().unwrap();
    let jobs = st
        .repos
        .get(&repo)
        .and_then(|r| r.jobs.get(&(run_id, attempt)))
        .cloned()
        .unwrap_or_default();
    Json(json!({
        "total_count": jobs.len(),
        "jobs": jobs,
    }))
    .into_response()
}

async fn ss_list(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    Path(repo): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> impl IntoResponse {
    let st = st.lock().unwrap();
    let wanted_name = q.get("name").cloned().unwrap_or_default();
    let group: i64 = q
        .get("runnerGroupId")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let found: Vec<Value> = st
        .scale_sets
        .values()
        .filter(|ss| {
            !ss.deleted && ss.repo == repo && ss.name == wanted_name && ss.runner_group_id == group
        })
        .map(|ss| {
            json!({
                "id": ss.id,
                "name": ss.name,
                "runnerGroupId": ss.runner_group_id,
                "labels": [{"name": ss.name, "type": "System"}],
            })
        })
        .collect();
    Json(json!({ "count": found.len(), "value": found }))
}

async fn ss_get_by_id(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    Path((repo, id)): Path<(String, i64)>,
) -> impl IntoResponse {
    let st = st.lock().unwrap();
    match st.scale_sets.get(&id) {
        Some(ss) if !ss.deleted && ss.repo == repo => Json(json!({
            "id": ss.id,
            "name": ss.name,
            "runnerGroupId": ss.runner_group_id,
            "labels": [{"name": ss.name, "type": "System"}],
        }))
        .into_response(),
        _ => (StatusCode::NOT_FOUND, Json(json!({"message": "not found"}))).into_response(),
    }
}

async fn ss_create(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    Path(repo): Path<String>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let mut st = st.lock().unwrap();
    let name = body["name"].as_str().unwrap_or_default().to_owned();
    let group = body["runnerGroupId"].as_i64().unwrap_or(1);
    assert_eq!(body["RunnerSetting"]["disableUpdate"], json!(true));
    if st
        .scale_sets
        .values()
        .any(|ss| !ss.deleted && ss.repo == repo && ss.name == name)
    {
        return (StatusCode::CONFLICT, Json(json!({"message": "exists"}))).into_response();
    }
    let id = st.next_scale_set_id;
    st.next_scale_set_id += 1;
    st.scale_sets.insert(
        id,
        MockScaleSet {
            id,
            repo,
            name: name.clone(),
            runner_group_id: group,
            deleted: false,
        },
    );
    if let Some(queued) = st.initial_messages_by_label.remove(&name) {
        st.messages_by_set.entry(id).or_default().extend(queued);
        st.message_ready.notify_waiters();
    }
    Json(json!({
        "id": id,
        "name": name,
        "runnerGroupId": group,
        "labels": [{"name": name, "type": "System"}],
    }))
    .into_response()
}

async fn ss_delete(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    Path((_repo, id)): Path<(String, i64)>,
) -> impl IntoResponse {
    let mut st = st.lock().unwrap();
    if let Some(ss) = st.scale_sets.get_mut(&id) {
        ss.deleted = true;
    }
    StatusCode::NO_CONTENT
}

async fn ss_create_session(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    Path((_repo, id)): Path<(String, i64)>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let mut st = st.lock().unwrap();
    if st
        .sessions
        .values()
        .any(|s| !s.deleted && s.scale_set_id == id)
    {
        return (
            StatusCode::CONFLICT,
            Json(json!({"message": "session already exists for scale set"})),
        )
            .into_response();
    }
    let sid = Uuid::new_v4().to_string();
    st.sessions.insert(
        sid.clone(),
        MockSession {
            scale_set_id: id,
            active_token: CANARY_QUEUE_TOKEN.to_owned(),
            deleted: false,
        },
    );
    let queue_url = format!(
        "{}/queue/{id}/messages?api-version=6.0-preview",
        st.base_url
    );
    st.session_created.notify_waiters();
    Json(json!({
        "sessionId": sid,
        "ownerName": body["ownerName"],
        "messageQueueUrl": queue_url,
        "messageQueueAccessToken": CANARY_QUEUE_TOKEN,
    }))
    .into_response()
}

async fn ss_refresh_session(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    Path((_repo, id, sid)): Path<(String, i64, String)>,
) -> impl IntoResponse {
    let st = st.lock().unwrap();
    let queue_url = format!(
        "{}/queue/{id}/messages?api-version=6.0-preview",
        st.base_url
    );
    Json(json!({
        "sessionId": sid,
        "ownerName": "orbit-gateway",
        "messageQueueUrl": queue_url,
        "messageQueueAccessToken": CANARY_QUEUE_TOKEN,
    }))
}

async fn ss_delete_session(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    Path((_repo, _id, sid)): Path<(String, i64, String)>,
) -> impl IntoResponse {
    let mut st = st.lock().unwrap();
    if let Some(s) = st.sessions.get_mut(&sid) {
        s.deleted = true;
    }
    StatusCode::NO_CONTENT
}

async fn ss_get_message(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    headers: HeaderMap,
    Path(set_id): Path<i64>,
) -> impl IntoResponse {
    let Some(token) = bearer(&headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if !st.lock().unwrap().has_valid_session_token(set_id, token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Some(cap) = headers
        .get("X-ScaleSetMaxCapacity")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u32>().ok())
    {
        st.lock().unwrap().max_capacities_seen.push(cap);
    }
    let notify = {
        let mut st = st.lock().unwrap();
        if let Some(msg) = st
            .messages_by_set
            .get_mut(&set_id)
            .and_then(VecDeque::pop_front)
        {
            return (StatusCode::OK, Json(msg)).into_response();
        }
        Arc::clone(&st.message_ready)
    };
    let _ = tokio::time::timeout(Duration::from_millis(80), notify.notified()).await;
    let mut st = st.lock().unwrap();
    if let Some(msg) = st
        .messages_by_set
        .get_mut(&set_id)
        .and_then(VecDeque::pop_front)
    {
        (StatusCode::OK, Json(msg)).into_response()
    } else {
        StatusCode::ACCEPTED.into_response()
    }
}

async fn ss_delete_message(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    headers: HeaderMap,
    Path((set_id, msg_id)): Path<(i64, i64)>,
) -> impl IntoResponse {
    let Some(token) = bearer(&headers) else {
        return StatusCode::UNAUTHORIZED;
    };
    let mut st = st.lock().unwrap();
    if !st.has_valid_session_token(set_id, token) {
        return StatusCode::UNAUTHORIZED;
    }
    st.deleted_messages.push(msg_id);
    StatusCode::NO_CONTENT
}

async fn ss_acquire_jobs(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    headers: HeaderMap,
    Path((_repo, set_id)): Path<(String, i64)>,
    Json(ids): Json<Vec<i64>>,
) -> impl IntoResponse {
    let Some(token) = bearer(&headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let mut st = st.lock().unwrap();
    if !st.has_valid_session_token(set_id, token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    for &id in &ids {
        st.acquired_jobs.push((set_id, id));
    }
    Json(json!({ "count": ids.len(), "value": ids })).into_response()
}

async fn ss_generate_jit(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    Path((_repo, set_id)): Path<(String, i64)>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let mut st = st.lock().unwrap();
    let id = st.next_runner_id;
    st.next_runner_id += 1;
    let name = body["name"].as_str().unwrap_or_default().to_owned();
    st.jit_configs_minted += 1;
    st.runners.insert(
        id,
        MockRunner {
            id,
            name: name.clone(),
            scale_set_id: set_id,
            deleted: false,
        },
    );
    Json(json!({
        "runner": {
            "id": id,
            "name": name,
            "runnerScaleSetId": set_id,
        },
        "encodedJITConfig": format!("{CANARY_JIT_PREFIX}{id}fQ=="),
    }))
}

async fn ss_get_runner(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    Path((_repo, runner_id)): Path<(String, i64)>,
) -> impl IntoResponse {
    let st = st.lock().unwrap();
    match st.runners.get(&runner_id) {
        Some(r) if !r.deleted => Json(json!({
            "id": r.id,
            "name": r.name,
            "runnerScaleSetId": r.scale_set_id,
        }))
        .into_response(),
        _ => (StatusCode::NOT_FOUND, Json(json!({"message": "not found"}))).into_response(),
    }
}

async fn ss_get_runner_by_name(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    Path(_repo): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> impl IntoResponse {
    let st = st.lock().unwrap();
    let name = q.get("agentName").cloned().unwrap_or_default();
    let found: Vec<Value> = st
        .runners
        .values()
        .filter(|r| !r.deleted && r.name == name)
        .map(|r| {
            json!({
                "id": r.id,
                "name": r.name,
                "runnerScaleSetId": r.scale_set_id,
            })
        })
        .collect();
    Json(json!({ "count": found.len(), "value": found }))
}

async fn ss_remove_runner(
    State(st): State<Arc<Mutex<MockGitHubState>>>,
    Path((_repo, runner_id)): Path<(String, i64)>,
) -> impl IntoResponse {
    let mut st = st.lock().unwrap();
    if let Some(r) = st.runners.get_mut(&runner_id) {
        r.deleted = true;
    }
    st.removed_runners.push(runner_id);
    StatusCode::NO_CONTENT
}

type AvailableJobTuple<'a> = (
    i64,
    &'a str,
    &'a str,
    i64,
    &'a str,
    &'a str,
    &'a str,
    &'a str,
);

fn job_available_message(msg_id: i64, jobs: Vec<AvailableJobTuple<'_>>) -> Value {
    let entries: Vec<Value> = jobs
        .into_iter()
        .map(
            |(req_id, repo_name, queue_job_id, run_id, workflow_path, job_name, label, event)| {
                json!({
                    "messageType": "JobAvailable",
                    "runnerRequestId": req_id,
                    "ownerName": MACOS_NATIVE_APPROVED_ORGANIZATION,
                    "repositoryName": repo_name,
                    "jobId": queue_job_id,
                    "jobDisplayName": job_name,
                    "workflowRunId": run_id,
                    "jobWorkflowRef": format!("{MACOS_NATIVE_APPROVED_ORGANIZATION}/{repo_name}/{workflow_path}@refs/heads/main"),
                    "eventName": event,
                    "requestLabels": [label],
                })
            },
        )
        .collect();
    json!({
        "messageId": msg_id,
        "messageType": "RunnerScaleSetJobMessages",
        "body": serde_json::to_string(&entries).unwrap(),
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "test fixture helper constructs a full Scale Set JobCompleted message"
)]
fn job_completed_message(
    msg_id: i64,
    req_id: i64,
    repo_name: &str,
    queue_job_id: &str,
    run_id: i64,
    workflow_path: &str,
    job_name: &str,
    runner_id: i64,
    runner_name: &str,
    result: &str,
) -> Value {
    let entries = vec![json!({
        "messageType": "JobCompleted",
        "runnerRequestId": req_id,
        "ownerName": MACOS_NATIVE_APPROVED_ORGANIZATION,
        "repositoryName": repo_name,
        "jobId": queue_job_id,
        "jobDisplayName": job_name,
        "workflowRunId": run_id,
        "jobWorkflowRef": format!("{MACOS_NATIVE_APPROVED_ORGANIZATION}/{repo_name}/{workflow_path}@refs/heads/main"),
        "eventName": MACOS_NATIVE_EVENT,
        "runnerId": runner_id,
        "runnerName": runner_name,
        "result": result,
    })];
    json!({
        "messageId": msg_id,
        "messageType": "RunnerScaleSetJobMessages",
        "body": serde_json::to_string(&entries).unwrap(),
    })
}

async fn call_with_headers(
    state: &TestState,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = state.app.request(method, uri);
    for &(name, value) in headers {
        req = req.header(name, value);
    }
    if let Some(body) = body {
        req = req.json(body);
    }
    let res = req.await;
    (
        res.status(),
        serde_json::from_str(&res.text()).unwrap_or(Value::Null),
    )
}

fn build_app(
    gh: &SyntheticGitHub,
    policy: MacosNativePolicy,
    handler: impl Fn(&str, &str, &Value) -> orbit_proto::ActionResult + Send + Sync + 'static,
) -> laravel::Application {
    let base_url = gh.base_url.clone();
    let handler = Arc::new(handler);
    crate::app::testing_builder(move |s| {
        s.github_api = base_url.clone().into();
        s.macos_scaleset_policy = policy.clone();
        let h = Arc::clone(&handler);
        let agent =
            bus::fake::Agent::new_with_receipt(move |node, kind, params| h(node, kind, params));
        s.bus = Arc::new(bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
    .create()
}

async fn seed_nick_and_app(s: &TestState, app_id: Option<i64>, online: bool) {
    record_serving().await;
    let now = Utc::now();
    // Enrolled macOS agent node `nick` with ZERO `app-dev` role and ZERO VM/Incus config.
    db::insert_node(MACOS_NATIVE_NODE, "10.44.0.77", &[], now)
        .await
        .unwrap();
    db::node_settings::set_platform(MACOS_NATIVE_NODE, "macos")
        .await
        .unwrap();
    let agent = s.bus.agent().unwrap();
    db::record_seal_key(MACOS_NATIVE_NODE, &agent.seal_key(MACOS_NATIVE_NODE))
        .await
        .unwrap();
    if online {
        crate::presence::test_seen(MACOS_NATIVE_NODE, "0.1.0", now)
            .await
            .unwrap();
    }
    if let Some(app_id) = app_id {
        let identity = db::github::Identity {
            app_id,
            slug: "orbit-nckrtl".into(),
            name: "Orbit Nckrtl".into(),
            owner: MACOS_NATIVE_APPROVED_ORGANIZATION.into(),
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

fn repo_a_body(run_id: i64, job_name: &str, job_id: i64) -> Value {
    json!({
        "node": MACOS_NATIVE_NODE,
        "opt_in": true,
        "scale_set_name": REPO_A_LABEL,
        "organization": MACOS_NATIVE_APPROVED_ORGANIZATION,
        "installation_id": MACOS_NATIVE_APPROVED_INSTALLATION_ID,
        "repository": REPO_A_FULL,
        "repository_id": REPO_A_ID,
        "workflow_path": REPO_A_WORKFLOW,
        "git_ref": REPO_A_REF,
        "head_sha": REPO_A_SHA,
        "run_id": run_id,
        "run_attempt": 1,
        "job_name": job_name,
        "job_id": job_id,
        "wait_timeout_seconds": 15,
        "job_timeout_seconds": 30,
        "teardown_timeout_seconds": 15,
    })
}

fn repo_b_body(run_id: i64, job_name: &str, job_id: i64) -> Value {
    json!({
        "node": MACOS_NATIVE_NODE,
        "opt_in": true,
        "scale_set_name": REPO_B_LABEL,
        "organization": MACOS_NATIVE_APPROVED_ORGANIZATION,
        "installation_id": MACOS_NATIVE_APPROVED_INSTALLATION_ID,
        "repository": REPO_B_FULL,
        "repository_id": REPO_B_ID,
        "workflow_path": REPO_B_WORKFLOW,
        "git_ref": REPO_B_REF,
        "head_sha": REPO_B_SHA,
        "run_id": run_id,
        "run_attempt": 1,
        "job_name": job_name,
        "job_id": job_id,
        "wait_timeout_seconds": 15,
        "job_timeout_seconds": 30,
        "teardown_timeout_seconds": 15,
    })
}

async fn finished_within(s: &TestState, id: &str, max_wait: Duration) -> Value {
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        let (_, body) = call(s, Method::GET, &format!("/api/v1/operations/{id}"), None).await;
        if body["data"]["status"] != "running" && body["data"]["status"] != "queued" {
            return body["data"].clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "operation {id} did not settle within {max_wait:?}: {body}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_for_pending_count(agent: &bus::fake::Agent, wanted: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while agent.pending_count() < wanted {
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected {wanted} held orders, currently {}",
            agent.pending_count()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn assert_macos_tables_hold_no_canaries() {
    let set_rows: Vec<String> = db::sql(
        "SELECT coalesce(scale_set_name,'') || ' ' || coalesce(owner_name,'') || ' ' || \
         coalesce(session_id,'') || ' ' || coalesce(quarantine_reason,'') \
         FROM ci_scaleset_macos_sets",
    )
    .unwrap()
    .select()
    .await
    .unwrap()
    .into_iter()
    .map(|r| r.try_get(0).unwrap())
    .collect();
    for row in set_rows {
        assert_no_canaries("ci_scaleset_macos_sets", &row);
    }
    let assign_rows: Vec<String> = db::sql(
        "SELECT coalesce(run_id,'') || ' ' || coalesce(scale_set_name,'') || ' ' || \
         coalesce(runner_name,'') || ' ' || coalesce(order_id,'') || ' ' || \
         coalesce(quarantine_reason,'') \
         FROM ci_scaleset_macos_assignments",
    )
    .unwrap()
    .select()
    .await
    .unwrap()
    .into_iter()
    .map(|r| r.try_get(0).unwrap())
    .collect();
    for row in assign_rows {
        assert_no_canaries("ci_scaleset_macos_assignments", &row);
    }
}

#[tokio::test]
async fn overlapping_two_jobs_same_repo_and_third_waits_for_verified_slot_reuse() {
    let log_buf = logs();
    let log_start = log_buf.lock().unwrap().len();

    let gh = SyntheticGitHub::start();
    {
        let mut st = gh.state.lock().unwrap();
        let repo = st.repos.get_mut(REPO_A_NAME).unwrap();
        repo.add_run(5001, 1, REPO_A_WORKFLOW, REPO_A_SHA);
        repo.add_job(5001, 1, REPO_A_SHA, 9001, "macos-swift-a", REPO_A_LABEL);
        repo.add_job(5001, 1, REPO_A_SHA, 9002, "macos-swift-b", REPO_A_LABEL);
        repo.add_job(5001, 1, REPO_A_SHA, 9003, "macos-swift-c", REPO_A_LABEL);
        st.enqueue_for_label(
            REPO_A_LABEL,
            job_available_message(
                10,
                vec![
                    (
                        601,
                        REPO_A_NAME,
                        "qid-a",
                        5001,
                        REPO_A_WORKFLOW,
                        "macos-swift-a",
                        REPO_A_LABEL,
                        MACOS_NATIVE_EVENT,
                    ),
                    (
                        602,
                        REPO_A_NAME,
                        "qid-b",
                        5001,
                        REPO_A_WORKFLOW,
                        "macos-swift-b",
                        REPO_A_LABEL,
                        MACOS_NATIVE_EVENT,
                    ),
                    (
                        603,
                        REPO_A_NAME,
                        "qid-c",
                        5001,
                        REPO_A_WORKFLOW,
                        "macos-swift-c",
                        REPO_A_LABEL,
                        MACOS_NATIVE_EVENT,
                    ),
                ],
            ),
        );
    }

    let slot_counter = Arc::new(Mutex::new(0usize));
    let sc = Arc::clone(&slot_counter);
    let app = build_app(&gh, policy_single_repo(), move |node, kind, params| {
        assert_eq!(node, MACOS_NATIVE_NODE);
        assert_eq!(kind, action::CI_SCALESET_RUN);
        // Must strictly deserialize as MacosNative with ZERO Linux Incus metadata.
        let assignment: RunAssignment = serde_json::from_value(params.clone()).unwrap();
        let RunAssignment::MacosNative(req) = assignment else {
            panic!("expected RunAssignment::MacosNative, got {assignment:?}");
        };
        assert_eq!(params["target"], json!("macos_native"));
        assert!(params.get("container_name").is_none());
        assert!(params.get("image_alias").is_none());
        assert!(params.get("image_fingerprint").is_none());
        assert!(params.get("limits").is_none());
        let slot_idx = {
            let mut c = sc.lock().unwrap();
            let idx = *c % 2;
            *c += 1;
            idx
        };
        let outcome = RunOutcome::MacosNative(MacosRunResult {
            run_id: req.run_id,
            runner_name: req.runner_name,
            slot: format!("slot-{slot_idx}"),
            exit_code: 0,
            cleanup_verified: true,
            output_tail: "orbit-swift-proof ok arch=arm64".into(),
        });
        orbit_proto::ActionResult::success(Uuid::nil(), serde_json::to_value(outcome).unwrap())
    });

    app.scope(async || {
        let s = state(&app).await;
        seed_nick_and_app(&s, Some(MACOS_NATIVE_APPROVED_APP_ID), true).await;
        let agent = s.bus.agent().unwrap().clone();
        // Hold `ci.scaleset_run` receipts so we can observe TRUE overlapping execution!
        agent.hold_kind(action::CI_SCALESET_RUN);

        // 1. Submit A (with Idempotency-Key), verify idempotent replay, and verify duplicate job 409.
        let (st_a, body_a) = call_with_headers(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            &[("idempotency-key", "nick-job-a")],
            Some(repo_a_body(5001, "macos-swift-a", 9001)),
        )
        .await;
        assert_eq!(st_a, StatusCode::ACCEPTED, "{body_a}");
        let op_a = body_a["data"]["id"].as_str().unwrap().to_owned();

        let (st_replay, body_replay) = call_with_headers(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            &[("idempotency-key", "nick-job-a")],
            Some(repo_a_body(5001, "macos-swift-a", 9001)),
        )
        .await;
        assert_eq!(st_replay, StatusCode::ACCEPTED);
        assert_eq!(body_replay["data"]["id"].as_str(), Some(op_a.as_str()));

        let (st_dup, body_dup) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            Some(repo_a_body(5001, "macos-swift-a", 9001)),
        )
        .await;
        assert_eq!(st_dup, StatusCode::CONFLICT, "{body_dup}");
        assert_eq!(body_dup["error"]["code"], "ci.scaleset_duplicate_job");

        // 2. Submit B (claims slot 1) and C (enters waiting_slot because host cap is 2!).
        let (st_b, body_b) = call_with_headers(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            &[("idempotency-key", "nick-job-b")],
            Some(repo_a_body(5001, "macos-swift-b", 9002)),
        )
        .await;
        assert_eq!(st_b, StatusCode::ACCEPTED, "{body_b}");
        let op_b = body_b["data"]["id"].as_str().unwrap().to_owned();

        let (st_c, body_c) = call_with_headers(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            &[("idempotency-key", "nick-job-c")],
            Some(repo_a_body(5001, "macos-swift-c", 9003)),
        )
        .await;
        assert_eq!(st_c, StatusCode::ACCEPTED, "{body_c}");
        let op_c = body_c["data"]["id"].as_str().unwrap().to_owned();

        // Both A and B MUST reach `nick` concurrently while C waits in `waiting_slot`!
        wait_for_pending_count(&agent, 2).await;
        assert_eq!(agent.pending_count(), 2);
        {
            let rec_c = mdb::get_assignment(op_c.parse().unwrap())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(rec_c.phase, AssignmentPhase::WaitingSlot);
            assert_eq!(rec_c.host_slot, None);
            let gh_st = gh.state.lock().unwrap();
            assert_eq!(
                gh_st.jit_configs_minted, 2,
                "third waiting job must not mint JIT"
            );
            assert_eq!(
                gh_st.scale_sets.len(),
                1,
                "shared single Scale Set for same repo/label"
            );
            assert_eq!(gh_st.org_installation_calls, 0);
            assert_eq!(gh_st.org_reg_token_calls, 0);
            assert!(
                gh_st.max_capacities_seen.iter().all(|&c| c <= 2),
                "max capacity must never exceed 2: {:?}",
                gh_st.max_capacities_seen
            );
        }

        // Verify wire orders carry sealed boxes and ZERO plaintext canary JIT configs.
        for wire in agent.wire_orders() {
            let encoded = serde_json::to_string(&wire.order).unwrap();
            assert_no_canaries("sealed wire order", &encoded);
        }

        // 3. Complete ONLY A while B stays held on nick!
        let op_a_rec = mdb::get_assignment(op_a.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        let a_order_id = op_a_rec.order_id.clone().unwrap();

        // Emit GitHub JobCompleted + REST completed for A, then release ONLY A's receipt.
        {
            let mut gh_st = gh.state.lock().unwrap();
            let runner_id = op_a_rec.runner_id.unwrap();
            let runner_name = op_a_rec.runner_name.clone().unwrap();
            gh_st
                .repos
                .get_mut(REPO_A_NAME)
                .unwrap()
                .mark_job_completed(5001, 1, 9001, runner_id, &runner_name, "success");
            gh_st.enqueue_for_label(
                REPO_A_LABEL,
                job_completed_message(
                    20,
                    601,
                    REPO_A_NAME,
                    "qid-a",
                    5001,
                    REPO_A_WORKFLOW,
                    "macos-swift-a",
                    runner_id,
                    &runner_name,
                    "succeeded",
                ),
            );
        }
        assert!(s.bus.release_order(&a_order_id));

        let done_a = finished_within(&s, &op_a, Duration::from_secs(10)).await;
        assert_eq!(done_a["status"], "succeeded", "{done_a}");
        assert_eq!(done_a["result"]["host_slot"], 0);
        assert_eq!(done_a["result"]["teardown_verified"], true);

        // 4. Immediately after A verifies cleanup, C MUST wake up, reuse slot 0, and dispatch to
        //    nick while B is STILL running on slot 1 (again 2 concurrent orders held!).
        wait_for_pending_count(&agent, 2).await;
        {
            let rec_c = mdb::get_assignment(op_c.parse().unwrap())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                rec_c.host_slot,
                Some(0),
                "C must reuse verified-clean slot 0"
            );
            let gh_st = gh.state.lock().unwrap();
            assert_eq!(gh_st.jit_configs_minted, 3);
            assert_eq!(
                gh_st.scale_sets.len(),
                1,
                "C reuses the live shared Scale Set while B is still running"
            );
        }

        // 5. Release both B and C and verify full teardown of the shared Scale Set once the last
        //    assignment finishes!
        let op_b_rec = mdb::get_assignment(op_b.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        let op_c_rec = mdb::get_assignment(op_c.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        {
            let mut gh_st = gh.state.lock().unwrap();
            for (rec, job_id, req_id, qid, job_name, msg_id) in [
                (&op_b_rec, 9002, 602, "qid-b", "macos-swift-b", 21),
                (&op_c_rec, 9003, 603, "qid-c", "macos-swift-c", 22),
            ] {
                let rid = rec.runner_id.unwrap();
                let rname = rec.runner_name.clone().unwrap();
                gh_st
                    .repos
                    .get_mut(REPO_A_NAME)
                    .unwrap()
                    .mark_job_completed(5001, 1, job_id, rid, &rname, "success");
                gh_st.enqueue_for_label(
                    REPO_A_LABEL,
                    job_completed_message(
                        msg_id,
                        req_id,
                        REPO_A_NAME,
                        qid,
                        5001,
                        REPO_A_WORKFLOW,
                        job_name,
                        rid,
                        &rname,
                        "succeeded",
                    ),
                );
            }
        }
        s.bus.release_held();

        let done_b = finished_within(&s, &op_b, Duration::from_secs(10)).await;
        let done_c = finished_within(&s, &op_c, Duration::from_secs(10)).await;
        assert_eq!(done_b["status"], "succeeded", "{done_b}");
        assert_eq!(done_c["status"], "succeeded", "{done_c}");
        assert_eq!(done_c["result"]["host_slot"], 0);

        // Verify all 3 runners, session, and shared Scale Set are deleted on GitHub!
        {
            let gh_st = gh.state.lock().unwrap();
            assert_eq!(gh_st.removed_runners.len(), 3);
            assert!(gh_st.runners.values().all(|r| r.deleted));
            assert!(gh_st.sessions.values().all(|s| s.deleted));
            assert!(gh_st.scale_sets.values().all(|s| s.deleted));
            assert!(gh_st.deleted_messages.contains(&10));
        }

        // Verify both host slots are clean and free.
        let occ = mdb::host_slot_occupancy(MACOS_NATIVE_NODE).await.unwrap();
        assert_eq!(occ.active_slots, 0);
        assert_eq!(occ.quarantined_slots, 0);
        assert_eq!(occ.free_slot, Some(0));

        assert_macos_tables_hold_no_canaries().await;
        let captured_logs =
            String::from_utf8_lossy(&log_buf.lock().unwrap()[log_start..]).into_owned();
        assert_no_canaries("tracing logs", &captured_logs);
        assert_operations_hold_none_of(&all_canaries()).await;
    })
    .await;
}

#[tokio::test]
async fn host_wide_cap_two_across_two_private_repositories_no_vm_dependency() {
    let gh = SyntheticGitHub::start();
    {
        let mut st = gh.state.lock().unwrap();
        let a = st.repos.get_mut(REPO_A_NAME).unwrap();
        a.add_run(5101, 1, REPO_A_WORKFLOW, REPO_A_SHA);
        a.add_job(5101, 1, REPO_A_SHA, 9101, "macos-swift-a", REPO_A_LABEL);
        a.add_job(5101, 1, REPO_A_SHA, 9102, "macos-swift-b", REPO_A_LABEL);

        let b = st.repos.get_mut(REPO_B_NAME).unwrap();
        b.add_run(5201, 1, REPO_B_WORKFLOW, REPO_B_SHA);
        b.add_job(5201, 1, REPO_B_SHA, 9201, "beta-swift-1", REPO_B_LABEL);

        st.enqueue_for_label(
            REPO_A_LABEL,
            job_available_message(
                100,
                vec![
                    (
                        701,
                        REPO_A_NAME,
                        "qid-a1",
                        5101,
                        REPO_A_WORKFLOW,
                        "macos-swift-a",
                        REPO_A_LABEL,
                        MACOS_NATIVE_EVENT,
                    ),
                    (
                        702,
                        REPO_A_NAME,
                        "qid-a2",
                        5101,
                        REPO_A_WORKFLOW,
                        "macos-swift-b",
                        REPO_A_LABEL,
                        MACOS_NATIVE_EVENT,
                    ),
                ],
            ),
        );
        st.enqueue_for_label(
            REPO_B_LABEL,
            job_available_message(
                200,
                vec![(
                    801,
                    REPO_B_NAME,
                    "qid-b1",
                    5201,
                    REPO_B_WORKFLOW,
                    "beta-swift-1",
                    REPO_B_LABEL,
                    MACOS_NATIVE_EVENT,
                )],
            ),
        );
    }

    let app = build_app(&gh, policy_two_repos(), |_node, _kind, params| {
        let RunAssignment::MacosNative(req) = serde_json::from_value(params.clone()).unwrap()
        else {
            panic!("expected macos_native");
        };
        let out = RunOutcome::MacosNative(MacosRunResult {
            run_id: req.run_id,
            runner_name: req.runner_name,
            slot: "slot-0".into(),
            exit_code: 0,
            cleanup_verified: true,
            output_tail: "ok".into(),
        });
        orbit_proto::ActionResult::success(Uuid::nil(), serde_json::to_value(out).unwrap())
    });

    app.scope(async || {
        let s = state(&app).await;
        seed_nick_and_app(&s, Some(MACOS_NATIVE_APPROVED_APP_ID), true).await;
        let agent = s.bus.agent().unwrap().clone();
        agent.hold_kind(action::CI_SCALESET_RUN);

        let (_, b_a1) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            Some(repo_a_body(5101, "macos-swift-a", 9101)),
        )
        .await;
        let op_a1 = b_a1["data"]["id"].as_str().unwrap().to_owned();

        let (_, b_b1) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            Some(repo_b_body(5201, "beta-swift-1", 9201)),
        )
        .await;
        let op_b1 = b_b1["data"]["id"].as_str().unwrap().to_owned();

        // Third assignment from Repo A must wait because host-wide cap 2 spans BOTH Repo A & Repo B!
        let (_, b_a2) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            Some(repo_a_body(5101, "macos-swift-b", 9102)),
        )
        .await;
        let op_a2 = b_a2["data"]["id"].as_str().unwrap().to_owned();

        wait_for_pending_count(&agent, 2).await;
        assert_eq!(
            mdb::get_assignment(op_a2.parse().unwrap())
                .await
                .unwrap()
                .unwrap()
                .host_slot,
            None,
            "third job across projects must wait for verified slot"
        );
        assert_eq!(
            gh.state.lock().unwrap().scale_sets.len(),
            2,
            "each private repository gets its own repo-scoped Scale Set"
        );

        // Finish Beta job -> frees slot 1 -> Repo A's second job claims slot 1!
        let rec_b1 = mdb::get_assignment(op_b1.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        let b1_order_id = rec_b1.order_id.clone().unwrap();
        {
            let mut gh_st = gh.state.lock().unwrap();
            let rid = rec_b1.runner_id.unwrap();
            let rname = rec_b1.runner_name.clone().unwrap();
            gh_st
                .repos
                .get_mut(REPO_B_NAME)
                .unwrap()
                .mark_job_completed(5201, 1, 9201, rid, &rname, "success");
            gh_st.enqueue_for_label(
                REPO_B_LABEL,
                job_completed_message(
                    201,
                    801,
                    REPO_B_NAME,
                    "qid-b1",
                    5201,
                    REPO_B_WORKFLOW,
                    "beta-swift-1",
                    rid,
                    &rname,
                    "succeeded",
                ),
            );
        }
        assert!(s.bus.release_order(&b1_order_id));

        let done_b1 = finished_within(&s, &op_b1, Duration::from_secs(10)).await;
        assert_eq!(done_b1["status"], "succeeded", "{done_b1}");

        // Repo A's second job now claims freed slot 1!
        wait_for_pending_count(&agent, 2).await;
        let rec_a1 = mdb::get_assignment(op_a1.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        let rec_a2 = mdb::get_assignment(op_a2.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec_a2.host_slot, Some(1));
        {
            let mut gh_st = gh.state.lock().unwrap();
            for (rec, job_id, req_id, qid, jname, mid) in [
                (&rec_a1, 9101, 701, "qid-a1", "macos-swift-a", 101),
                (&rec_a2, 9102, 702, "qid-a2", "macos-swift-b", 102),
            ] {
                let rid = rec.runner_id.unwrap();
                let rname = rec.runner_name.clone().unwrap();
                gh_st
                    .repos
                    .get_mut(REPO_A_NAME)
                    .unwrap()
                    .mark_job_completed(5101, 1, job_id, rid, &rname, "success");
                gh_st.enqueue_for_label(
                    REPO_A_LABEL,
                    job_completed_message(
                        mid,
                        req_id,
                        REPO_A_NAME,
                        qid,
                        5101,
                        REPO_A_WORKFLOW,
                        jname,
                        rid,
                        &rname,
                        "succeeded",
                    ),
                );
            }
        }
        s.bus.release_held();
        assert_eq!(
            finished_within(&s, &op_a1, Duration::from_secs(10)).await["status"],
            "succeeded"
        );
        assert_eq!(
            finished_within(&s, &op_a2, Duration::from_secs(10)).await["status"],
            "succeeded"
        );
        assert!(
            gh.state
                .lock()
                .unwrap()
                .scale_sets
                .values()
                .all(|ss| ss.deleted)
        );
        assert_operations_hold_none_of(&all_canaries()).await;
    })
    .await;
}

#[tokio::test]
async fn independent_cancellation_of_running_and_waiting_assignments_preserves_sibling() {
    let gh = SyntheticGitHub::start();
    {
        let mut st = gh.state.lock().unwrap();
        let a = st.repos.get_mut(REPO_A_NAME).unwrap();
        a.add_run(5301, 1, REPO_A_WORKFLOW, REPO_A_SHA);
        a.add_job(5301, 1, REPO_A_SHA, 9301, "macos-swift-a", REPO_A_LABEL);
        a.add_job(5301, 1, REPO_A_SHA, 9302, "macos-swift-b", REPO_A_LABEL);
        a.add_job(5301, 1, REPO_A_SHA, 9303, "macos-swift-c", REPO_A_LABEL);
        a.add_job(5301, 1, REPO_A_SHA, 9304, "macos-swift-d", REPO_A_LABEL);
        st.enqueue_for_label(
            REPO_A_LABEL,
            job_available_message(
                300,
                vec![
                    (
                        901,
                        REPO_A_NAME,
                        "qid-ca",
                        5301,
                        REPO_A_WORKFLOW,
                        "macos-swift-a",
                        REPO_A_LABEL,
                        MACOS_NATIVE_EVENT,
                    ),
                    (
                        902,
                        REPO_A_NAME,
                        "qid-cb",
                        5301,
                        REPO_A_WORKFLOW,
                        "macos-swift-b",
                        REPO_A_LABEL,
                        MACOS_NATIVE_EVENT,
                    ),
                    (
                        903,
                        REPO_A_NAME,
                        "qid-cc",
                        5301,
                        REPO_A_WORKFLOW,
                        "macos-swift-c",
                        REPO_A_LABEL,
                        MACOS_NATIVE_EVENT,
                    ),
                ],
            ),
        );
    }

    let cancel_calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let cc = Arc::clone(&cancel_calls);
    let first_run_info = Arc::new(Mutex::new(Option::<(String, String)>::None));
    let fri = Arc::clone(&first_run_info);

    let app = build_app(&gh, policy_single_repo(), move |_node, kind, params| {
        if kind == CancelOrder::KIND {
            let target_order = params["id"].as_str().unwrap_or_default().to_owned();
            cc.lock().unwrap().push(target_order);
            return orbit_proto::ActionResult::success(
                Uuid::nil(),
                serde_json::to_value(CancelOrderReply::Signaled).unwrap(),
            );
        }
        assert_eq!(kind, action::CI_SCALESET_RUN);
        let RunAssignment::MacosNative(req) = serde_json::from_value(params.clone()).unwrap()
        else {
            panic!("expected macos_native");
        };
        let mut guard = fri.lock().unwrap();
        if guard.is_none() {
            // Return a cancelled + verified MacosCleanupEvidence receipt for the first dispatched
            // order (which we will cancel via API).
            *guard = Some((req.run_id.clone(), req.runner_name.clone()));
            let ev = CleanupAttestation::MacosNative(MacosCleanupEvidence {
                run_id: req.run_id,
                runner_name: req.runner_name,
                cleanup_verified: true,
                disposition: CleanupDisposition::RemovedAndAbsent,
            });
            return orbit_proto::ActionResult::failure_with_output(
                Uuid::nil(),
                orbit_proto::ActionError::coded(orbit_proto::rpc::CANCELLED, "cancelled"),
                serde_json::to_value(ev).unwrap(),
            );
        }
        let out = RunOutcome::MacosNative(MacosRunResult {
            run_id: req.run_id,
            runner_name: req.runner_name,
            slot: "slot-1".into(),
            exit_code: 0,
            cleanup_verified: true,
            output_tail: "sibling ok".into(),
        });
        orbit_proto::ActionResult::success(Uuid::nil(), serde_json::to_value(out).unwrap())
    });

    app.scope(async || {
        let s = state(&app).await;
        seed_nick_and_app(&s, Some(MACOS_NATIVE_APPROVED_APP_ID), true).await;
        let agent = s.bus.agent().unwrap().clone();
        agent.hold_kind(action::CI_SCALESET_RUN);

        let (_, ba) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            Some(repo_a_body(5301, "macos-swift-a", 9301)),
        )
        .await;
        let op_a = ba["data"]["id"].as_str().unwrap().to_owned();

        let (_, bb) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            Some(repo_a_body(5301, "macos-swift-b", 9302)),
        )
        .await;
        let op_b = bb["data"]["id"].as_str().unwrap().to_owned();

        let (_, bc) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            Some(repo_a_body(5301, "macos-swift-c", 9303)),
        )
        .await;
        let op_c = bc["data"]["id"].as_str().unwrap().to_owned();

        // Also submit D (waiting_slot) and cancel it independently while waiting!
        let (_, bd) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            Some(repo_a_body(5301, "macos-swift-d", 9304)),
        )
        .await;
        let op_d = bd["data"]["id"].as_str().unwrap().to_owned();

        wait_for_pending_count(&agent, 2).await;

        // Cancel waiting D -> settles immediately without touching A or B.
        let (st_cancel_d, _) = call(
            &s,
            Method::POST,
            &format!("/api/v1/operations/{op_d}/cancel"),
            None,
        )
        .await;
        assert_eq!(st_cancel_d, StatusCode::ACCEPTED);
        let done_d = finished_within(&s, &op_d, Duration::from_secs(5)).await;
        assert_eq!(done_d["status"], "cancelled", "{done_d}");
        assert_eq!(
            mdb::get_assignment(op_d.parse().unwrap())
                .await
                .unwrap()
                .unwrap()
                .phase,
            AssignmentPhase::Cleaned
        );

        // Identify whichever of A or B received the first dispatched order (with cancelled receipt).
        let first_run_id = first_run_info.lock().unwrap().clone().unwrap().0;
        let rec_a = mdb::get_assignment(op_a.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        let rec_b = mdb::get_assignment(op_b.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        let (
            cancelled_op,
            cancelled_rec,
            sibling_op,
            sibling_rec,
            sibling_job_id,
            sibling_req_id,
            sibling_qid,
            sibling_jname,
        ) = if rec_a.run_id == first_run_id {
            (
                op_a,
                rec_a,
                op_b,
                rec_b,
                9302,
                902,
                "qid-cb",
                "macos-swift-b",
            )
        } else {
            (
                op_b,
                rec_b,
                op_a,
                rec_a,
                9301,
                901,
                "qid-ca",
                "macos-swift-a",
            )
        };

        // Cancel ONLY `cancelled_op`!
        let (st_cancel, _) = call(
            &s,
            Method::POST,
            &format!("/api/v1/operations/{cancelled_op}/cancel"),
            None,
        )
        .await;
        assert_eq!(st_cancel, StatusCode::ACCEPTED);

        // Wait briefly for CancelOrder RPC to arrive, then release ONLY cancelled_op's receipt.
        let cancel_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while cancel_calls.lock().unwrap().is_empty() {
            assert!(tokio::time::Instant::now() < cancel_deadline);
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(
            cancel_calls.lock().unwrap().as_slice(),
            &[cancelled_rec.order_id.clone().unwrap()]
        );

        assert!(
            s.bus
                .release_order(cancelled_rec.order_id.as_deref().unwrap())
        );

        let done_cancelled = finished_within(&s, &cancelled_op, Duration::from_secs(10)).await;
        assert_eq!(done_cancelled["status"], "cancelled", "{done_cancelled}");
        assert_eq!(
            mdb::get_assignment(cancelled_op.parse().unwrap())
                .await
                .unwrap()
                .unwrap()
                .phase,
            AssignmentPhase::Cleaned,
            "verified MacosCleanupEvidence must clear cancelled slot without quarantine"
        );

        // Waiting C must immediately claim the cancelled slot while sibling keeps running!
        wait_for_pending_count(&agent, 2).await;
        let rec_c = mdb::get_assignment(op_c.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec_c.host_slot, cancelled_rec.host_slot);

        // Finish both sibling and C cleanly!
        {
            let mut gh_st = gh.state.lock().unwrap();
            for (rec, jid, req_id, qid, jname, mid) in [
                (
                    &sibling_rec,
                    sibling_job_id,
                    sibling_req_id,
                    sibling_qid,
                    sibling_jname,
                    301,
                ),
                (&rec_c, 9303, 903, "qid-cc", "macos-swift-c", 302),
            ] {
                let rid = rec.runner_id.unwrap();
                let rname = rec.runner_name.clone().unwrap();
                gh_st
                    .repos
                    .get_mut(REPO_A_NAME)
                    .unwrap()
                    .mark_job_completed(5301, 1, jid, rid, &rname, "success");
                gh_st.enqueue_for_label(
                    REPO_A_LABEL,
                    job_completed_message(
                        mid,
                        req_id,
                        REPO_A_NAME,
                        qid,
                        5301,
                        REPO_A_WORKFLOW,
                        jname,
                        rid,
                        &rname,
                        "succeeded",
                    ),
                );
            }
        }
        s.bus.release_held();
        assert_eq!(
            finished_within(&s, &sibling_op, Duration::from_secs(10)).await["status"],
            "succeeded"
        );
        assert_eq!(
            finished_within(&s, &op_c, Duration::from_secs(10)).await["status"],
            "succeeded"
        );
        assert_operations_hold_none_of(&all_canaries()).await;
    })
    .await;
}

#[tokio::test]
async fn denial_cases_opt_in_public_sabre_untrusted_job_bad_actor_and_visibility_flip() {
    // 1. Default disabled Hub refuses well-formed request with 409 ci.macos_native_disabled,
    //    and refuses opt_in=false, public repo, Sabre fixture, Incus fields, and secrets with 422.
    let gh_disabled = SyntheticGitHub::start();
    let app_disabled = build_app(&gh_disabled, MacosNativePolicy::disabled(), |_, _, _| {
        unreachable!("no Technician order may be dispatched on denial")
    });
    app_disabled
        .scope(async || {
            let s = state(&app_disabled).await;
            seed_nick_and_app(&s, Some(MACOS_NATIVE_APPROVED_APP_ID), true).await;

            let (st, b) = call(
                &s,
                Method::POST,
                "/api/v1/ci/scaleset/macos-native",
                Some(repo_a_body(5401, "macos-swift-a", 9401)),
            )
            .await;
            assert_eq!(st, StatusCode::CONFLICT, "{b}");
            assert_eq!(b["error"]["code"], "ci.macos_native_disabled");

            // Various 422 validation denials.
            let mut bad_cases: Vec<(&str, Value)> = Vec::new();
            let mut no_opt_in = repo_a_body(5401, "macos-swift-a", 9401);
            no_opt_in["opt_in"] = json!(false);
            bad_cases.push(("opt_in_false", no_opt_in));

            let mut public_repo = repo_a_body(5401, "macos-swift-a", 9401);
            public_repo["repository"] = json!(FORBIDDEN_PUBLIC_REPOSITORY);
            public_repo["repository_id"] = json!(FORBIDDEN_PUBLIC_REPOSITORY_ID);
            bad_cases.push(("public_repo", public_repo));

            let mut sabre_repo = repo_a_body(5401, "macos-swift-a", 9401);
            sabre_repo["repository"] = json!(FORBIDDEN_SABRE_REPOSITORY);
            sabre_repo["repository_id"] = json!(FORBIDDEN_SABRE_REPOSITORY_ID);
            bad_cases.push(("sabre_repo", sabre_repo));

            let mut sabre_label = repo_a_body(5401, "macos-swift-a", 9401);
            sabre_label["scale_set_name"] = json!(FORBIDDEN_SABRE_SCALE_SET_NAME);
            bad_cases.push(("sabre_label", sabre_label));

            let mut incus_field = repo_a_body(5401, "macos-swift-a", 9401);
            incus_field["image_alias"] = json!("orbit-ci-runner-2.339.0");
            bad_cases.push(("incus_field", incus_field));

            let mut secret_field = repo_a_body(5401, "macos-swift-a", 9401);
            secret_field["jit_config"] = json!("secret");
            bad_cases.push(("secret_field", secret_field));

            let mut wrong_node = repo_a_body(5401, "macos-swift-a", 9401);
            wrong_node["node"] = json!("sabre");
            bad_cases.push(("wrong_node", wrong_node));

            for (name, body) in bad_cases {
                let (st, resp) = call(
                    &s,
                    Method::POST,
                    "/api/v1/ci/scaleset/macos-native",
                    Some(body),
                )
                .await;
                assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{name}: {resp}");
                assert_eq!(resp["error"]["code"], "validation.failed", "{name}");
            }
            assert_eq!(operation_count().await, 0);
        })
        .await;

    // 2. Enabled Hub: untrusted queue job, bad actor, and live visibility flip to public all fail
    //    closed with ZERO JIT minted and ZERO Technician orders!
    let gh = SyntheticGitHub::start();
    let app = build_app(&gh, policy_single_repo(), |_, _, _| {
        panic!("no Technician order may ever be dispatched for denied jobs")
    });
    app.scope(async || {
        let s = state(&app).await;
        // Start with mismatched GitHub App ID -> 409 scaleset.not_authorized.
        seed_nick_and_app(&s, Some(999_999), true).await;
        let (st, b) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            Some(repo_a_body(5402, "macos-swift-a", 9402)),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{b}");
        assert_eq!(b["error"]["code"], "scaleset.not_authorized");

        // Update App ID to approved 5011494.
        db::sql("UPDATE github_app SET app_id = ?1")
            .unwrap()
            .bind(MACOS_NATIVE_APPROVED_APP_ID)
            .update()
            .await
            .unwrap();

        // Case 2a: Untrusted/unapproved job arrives on Scale Set queue -> scaleset.unexpected_job!
        {
            let mut st = gh.state.lock().unwrap();
            let a = st.repos.get_mut(REPO_A_NAME).unwrap();
            a.add_run(5402, 1, REPO_A_WORKFLOW, REPO_A_SHA);
            a.add_job(5402, 1, REPO_A_SHA, 9402, "macos-swift-a", REPO_A_LABEL);
            st.enqueue_for_label(
                REPO_A_LABEL,
                job_available_message(
                    401,
                    vec![(
                        940,
                        REPO_A_NAME,
                        "qid-untrusted",
                        999_999,
                        ".github/workflows/evil.yml",
                        "untrusted-job",
                        REPO_A_LABEL,
                        "pull_request",
                    )],
                ),
            );
        }
        let (st1, b1) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            Some(repo_a_body(5402, "macos-swift-a", 9402)),
        )
        .await;
        assert_eq!(st1, StatusCode::ACCEPTED);
        let done1 = finished_within(
            &s,
            b1["data"]["id"].as_str().unwrap(),
            Duration::from_secs(10),
        )
        .await;
        assert_eq!(done1["status"], "failed", "{done1}");
        assert_eq!(done1["error_code"], "scaleset.unexpected_job", "{done1}");
        assert_eq!(gh.state.lock().unwrap().jit_configs_minted, 0);
        assert!(gh.state.lock().unwrap().acquired_jobs.is_empty());

        // Case 2b: Untrusted actor in GitHub REST run attempt -> scaleset.correlation_mismatch!
        {
            let mut st = gh.state.lock().unwrap();
            let a = st.repos.get_mut(REPO_A_NAME).unwrap();
            a.add_run(5403, 1, REPO_A_WORKFLOW, REPO_A_SHA);
            a.runs.get_mut(&(5403, 1)).unwrap()["actor"]["login"] = json!("untrusted-user");
            a.add_job(5403, 1, REPO_A_SHA, 9403, "macos-swift-a", REPO_A_LABEL);
            st.enqueue_for_label(
                REPO_A_LABEL,
                job_available_message(
                    402,
                    vec![(
                        941,
                        REPO_A_NAME,
                        "qid-actor",
                        5403,
                        REPO_A_WORKFLOW,
                        "macos-swift-a",
                        REPO_A_LABEL,
                        MACOS_NATIVE_EVENT,
                    )],
                ),
            );
        }
        let (st2, b2) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            Some(repo_a_body(5403, "macos-swift-a", 9403)),
        )
        .await;
        assert_eq!(st2, StatusCode::ACCEPTED);
        let done2 = finished_within(
            &s,
            b2["data"]["id"].as_str().unwrap(),
            Duration::from_secs(10),
        )
        .await;
        assert_eq!(done2["status"], "failed", "{done2}");
        assert_eq!(
            done2["error_code"], "scaleset.correlation_mismatch",
            "{done2}"
        );
        assert_eq!(gh.state.lock().unwrap().jit_configs_minted, 0);

        // Case 2c: Repository flips from private to public right before acquisition -> scaleset.not_authorized!
        {
            let mut st = gh.state.lock().unwrap();
            let a = st.repos.get_mut(REPO_A_NAME).unwrap();
            a.metadata_calls = 0;
            a.flip_public_after_metadata_calls = Some(2);
            a.add_run(5404, 1, REPO_A_WORKFLOW, REPO_A_SHA);
            a.add_job(5404, 1, REPO_A_SHA, 9404, "macos-swift-a", REPO_A_LABEL);
            st.enqueue_for_label(
                REPO_A_LABEL,
                job_available_message(
                    403,
                    vec![(
                        942,
                        REPO_A_NAME,
                        "qid-vis",
                        5404,
                        REPO_A_WORKFLOW,
                        "macos-swift-a",
                        REPO_A_LABEL,
                        MACOS_NATIVE_EVENT,
                    )],
                ),
            );
        }
        let (st3, b3) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            Some(repo_a_body(5404, "macos-swift-a", 9404)),
        )
        .await;
        assert_eq!(st3, StatusCode::ACCEPTED);
        let done3 = finished_within(
            &s,
            b3["data"]["id"].as_str().unwrap(),
            Duration::from_secs(10),
        )
        .await;
        assert_eq!(done3["status"], "failed", "{done3}");
        assert_eq!(done3["error_code"], "scaleset.not_authorized", "{done3}");
        assert_eq!(gh.state.lock().unwrap().jit_configs_minted, 0);
        assert!(s.bus.agent().unwrap().runs().is_empty());
        assert_operations_hold_none_of(&all_canaries()).await;
    })
    .await;
}

#[tokio::test]
async fn unverified_cleanup_quarantines_only_affected_slot_and_two_quarantined_slots_block_new() {
    let gh = SyntheticGitHub::start();
    {
        let mut st = gh.state.lock().unwrap();
        let a = st.repos.get_mut(REPO_A_NAME).unwrap();
        a.add_run(5501, 1, REPO_A_WORKFLOW, REPO_A_SHA);
        a.add_job(5501, 1, REPO_A_SHA, 9501, "macos-swift-a", REPO_A_LABEL);
        a.add_job(5501, 1, REPO_A_SHA, 9502, "macos-swift-b", REPO_A_LABEL);
        a.add_job(5501, 1, REPO_A_SHA, 9503, "macos-swift-c", REPO_A_LABEL);
        a.add_job(5501, 1, REPO_A_SHA, 9504, "macos-swift-d", REPO_A_LABEL);
    }

    // Call 1 (slot 0): bare failure with NO MacosCleanupEvidence -> quarantines slot 0!
    // Call 2 (slot 1): clean success -> slot 1 stays healthy and free!
    // Call 3 (slot 1): ok receipt with `cleanup_verified: false` -> quarantines slot 1 too!
    let step = Arc::new(Mutex::new(0usize));
    let step_c = Arc::clone(&step);
    let app = build_app(&gh, policy_single_repo(), move |_node, _kind, params| {
        let RunAssignment::MacosNative(req) = serde_json::from_value(params.clone()).unwrap()
        else {
            panic!("expected macos_native");
        };
        let n = {
            let mut g = step_c.lock().unwrap();
            *g += 1;
            *g
        };
        match n {
            1 => orbit_proto::ActionResult::failure(
                Uuid::nil(),
                orbit_proto::ActionError::coded("ci.runner_exec_failed", "lost cleanup evidence"),
            ),
            2 => {
                let out = RunOutcome::MacosNative(MacosRunResult {
                    run_id: req.run_id,
                    runner_name: req.runner_name,
                    slot: "slot-1".into(),
                    exit_code: 0,
                    cleanup_verified: true,
                    output_tail: "ok".into(),
                });
                orbit_proto::ActionResult::success(Uuid::nil(), serde_json::to_value(out).unwrap())
            }
            _ => {
                let out = RunOutcome::MacosNative(MacosRunResult {
                    run_id: req.run_id,
                    runner_name: req.runner_name,
                    slot: "slot-1".into(),
                    exit_code: 0,
                    cleanup_verified: false,
                    output_tail: "unverified cleanup".into(),
                });
                orbit_proto::ActionResult::success(Uuid::nil(), serde_json::to_value(out).unwrap())
            }
        }
    });

    app.scope(async || {
        let s = state(&app).await;
        seed_nick_and_app(&s, Some(MACOS_NATIVE_APPROVED_APP_ID), true).await;

        // 1. Job A on slot 0 fails without CleanupEvidence -> preserves primary failure AND
        //    durably quarantines slot 0!
        gh.state.lock().unwrap().enqueue_for_label(
            REPO_A_LABEL,
            job_available_message(
                501,
                vec![(
                    951,
                    REPO_A_NAME,
                    "qid-qa",
                    5501,
                    REPO_A_WORKFLOW,
                    "macos-swift-a",
                    REPO_A_LABEL,
                    MACOS_NATIVE_EVENT,
                )],
            ),
        );
        let (_, ba) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            Some(repo_a_body(5501, "macos-swift-a", 9501)),
        )
        .await;
        let op_a = ba["data"]["id"].as_str().unwrap().to_owned();
        let done_a = finished_within(&s, &op_a, Duration::from_secs(10)).await;
        assert_eq!(done_a["status"], "failed", "{done_a}");
        assert_eq!(done_a["error_code"], "ci.runner_exec_failed");

        let occ1 = mdb::host_slot_occupancy(MACOS_NATIVE_NODE).await.unwrap();
        assert_eq!(occ1.quarantined_slots, 1);
        assert_eq!(
            occ1.free_slot,
            Some(1),
            "slot 0 quarantined; healthy slot 1 stays free"
        );

        // 2. Job B runs cleanly on remaining healthy slot 1!
        let agent = s.bus.agent().unwrap().clone();
        agent.hold_kind(action::CI_SCALESET_RUN);
        gh.state.lock().unwrap().enqueue_for_label(
            REPO_A_LABEL,
            job_available_message(
                502,
                vec![(
                    952,
                    REPO_A_NAME,
                    "qid-qb",
                    5501,
                    REPO_A_WORKFLOW,
                    "macos-swift-b",
                    REPO_A_LABEL,
                    MACOS_NATIVE_EVENT,
                )],
            ),
        );
        let (_, bb) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            Some(repo_a_body(5501, "macos-swift-b", 9502)),
        )
        .await;
        let op_b = bb["data"]["id"].as_str().unwrap().to_owned();
        wait_for_pending_count(&agent, 1).await;
        let rec_b = mdb::get_assignment(op_b.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec_b.host_slot, Some(1));
        {
            let mut gh_st = gh.state.lock().unwrap();
            let rid = rec_b.runner_id.unwrap();
            let rname = rec_b.runner_name.clone().unwrap();
            gh_st
                .repos
                .get_mut(REPO_A_NAME)
                .unwrap()
                .mark_job_completed(5501, 1, 9502, rid, &rname, "success");
            gh_st.enqueue_for_label(
                REPO_A_LABEL,
                job_completed_message(
                    503,
                    952,
                    REPO_A_NAME,
                    "qid-qb",
                    5501,
                    REPO_A_WORKFLOW,
                    "macos-swift-b",
                    rid,
                    &rname,
                    "succeeded",
                ),
            );
        }
        assert!(s.bus.release_order(rec_b.order_id.as_deref().unwrap()));
        let done_b = finished_within(&s, &op_b, Duration::from_secs(10)).await;
        assert_eq!(done_b["status"], "succeeded", "{done_b}");
        assert_eq!(done_b["result"]["host_slot"], 1);

        // 3. Job C claims slot 1 while Job D waits in `waiting_slot`. Job C finishes with
        //    `cleanup_verified: false` -> BOTH slots are now quarantined -> waiting Job D wakes
        //    and fails immediately with `scaleset.quarantined`, and new HTTP requests fail with
        //    `409 ci.scaleset_quarantined`!
        gh.state.lock().unwrap().enqueue_for_label(
            REPO_A_LABEL,
            job_available_message(
                504,
                vec![(
                    953,
                    REPO_A_NAME,
                    "qid-qc",
                    5501,
                    REPO_A_WORKFLOW,
                    "macos-swift-c",
                    REPO_A_LABEL,
                    MACOS_NATIVE_EVENT,
                )],
            ),
        );
        let (_, bc) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            Some(repo_a_body(5501, "macos-swift-c", 9503)),
        )
        .await;
        let op_c = bc["data"]["id"].as_str().unwrap().to_owned();
        wait_for_pending_count(&agent, 1).await;

        let (st_d, bd) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            Some(repo_a_body(5501, "macos-swift-d", 9504)),
        )
        .await;
        assert_eq!(st_d, StatusCode::ACCEPTED);
        let op_d = bd["data"]["id"].as_str().unwrap().to_owned();

        // Release Job C's unverified-cleanup receipt.
        s.bus.release_held();
        let done_c = finished_within(&s, &op_c, Duration::from_secs(10)).await;
        assert_eq!(done_c["status"], "failed", "{done_c}");
        assert_eq!(done_c["error_code"], "ci.runner_cleanup_failed");

        // Waiting Job D wakes immediately and fails with scaleset.quarantined!
        let done_d = finished_within(&s, &op_d, Duration::from_secs(5)).await;
        assert_eq!(done_d["status"], "failed", "{done_d}");
        assert_eq!(done_d["error_code"], "scaleset.quarantined", "{done_d}");

        // Any new admission is refused immediately with 409 ci.scaleset_quarantined!
        let (st_blocked, b_blocked) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            Some(repo_a_body(5502, "macos-swift-a", 9599)),
        )
        .await;
        assert_eq!(st_blocked, StatusCode::CONFLICT, "{b_blocked}");
        assert_eq!(b_blocked["error"]["code"], "ci.scaleset_quarantined");
        assert_operations_hold_none_of(&all_canaries()).await;
    })
    .await;
}

#[tokio::test]
async fn lost_reply_and_mismatched_cleanup_evidence_quarantine_only_affected_slot() {
    let gh = SyntheticGitHub::start();
    {
        let mut st = gh.state.lock().unwrap();
        let a = st.repos.get_mut(REPO_A_NAME).unwrap();
        a.add_run(5701, 1, REPO_A_WORKFLOW, REPO_A_SHA);
        a.add_job(5701, 1, REPO_A_SHA, 9701, "macos-swift-a", REPO_A_LABEL);
        a.add_job(5701, 1, REPO_A_SHA, 9702, "macos-swift-b", REPO_A_LABEL);
        a.add_job(5701, 1, REPO_A_SHA, 9703, "macos-swift-c", REPO_A_LABEL);
        st.enqueue_for_label(
            REPO_A_LABEL,
            job_available_message(
                701,
                vec![
                    (
                        971,
                        REPO_A_NAME,
                        "qid-la",
                        5701,
                        REPO_A_WORKFLOW,
                        "macos-swift-a",
                        REPO_A_LABEL,
                        MACOS_NATIVE_EVENT,
                    ),
                    (
                        972,
                        REPO_A_NAME,
                        "qid-lb",
                        5701,
                        REPO_A_WORKFLOW,
                        "macos-swift-b",
                        REPO_A_LABEL,
                        MACOS_NATIVE_EVENT,
                    ),
                ],
            ),
        );
    }

    // Call 1 & 2: normal success payloads (we drop Call 1's reply on the bus to simulate a lost
    // reply while Call 2 completes normally on slot 1!).
    // Call 3: failed receipt carrying mismatched `MacosCleanupEvidence` (wrong runner_name) ->
    // MUST quarantine slot 1 rather than trusting mismatched evidence!
    let step = Arc::new(Mutex::new(0usize));
    let step_c = Arc::clone(&step);
    let app = build_app(&gh, policy_single_repo(), move |_node, _kind, params| {
        let RunAssignment::MacosNative(req) = serde_json::from_value(params.clone()).unwrap()
        else {
            panic!("expected macos_native");
        };
        let n = {
            let mut g = step_c.lock().unwrap();
            *g += 1;
            *g
        };
        if n <= 2 {
            let out = RunOutcome::MacosNative(MacosRunResult {
                run_id: req.run_id,
                runner_name: req.runner_name,
                slot: format!("slot-{}", n - 1),
                exit_code: 0,
                cleanup_verified: true,
                output_tail: "ok".into(),
            });
            orbit_proto::ActionResult::success(Uuid::nil(), serde_json::to_value(out).unwrap())
        } else {
            let mismatched = CleanupAttestation::MacosNative(MacosCleanupEvidence {
                run_id: req.run_id,
                runner_name: "orbit-ci-nick-wrong-runner".into(),
                cleanup_verified: true,
                disposition: CleanupDisposition::RemovedAndAbsent,
            });
            orbit_proto::ActionResult::failure_with_output(
                Uuid::nil(),
                orbit_proto::ActionError::coded("ci.runner_exec_failed", "exec failed"),
                serde_json::to_value(mismatched).unwrap(),
            )
        }
    });

    app.scope(async || {
        let s = state(&app).await;
        seed_nick_and_app(&s, Some(MACOS_NATIVE_APPROVED_APP_ID), true).await;
        let agent = s.bus.agent().unwrap().clone();
        agent.hold_kind(action::CI_SCALESET_RUN);

        let (_, ba) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            Some(repo_a_body(5701, "macos-swift-a", 9701)),
        )
        .await;
        let op_a = ba["data"]["id"].as_str().unwrap().to_owned();

        let (_, bb) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            Some(repo_a_body(5701, "macos-swift-b", 9702)),
        )
        .await;
        let op_b = bb["data"]["id"].as_str().unwrap().to_owned();

        wait_for_pending_count(&agent, 2).await;

        let rec_a = mdb::get_assignment(op_a.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        let rec_b = mdb::get_assignment(op_b.parse().unwrap())
            .await
            .unwrap()
            .unwrap();

        // Simulate a lost Technician reply for A while B continues running on slot 1!
        assert!(s.bus.lose_order_reply(rec_a.order_id.as_deref().unwrap()));

        let done_a = finished_within(&s, &op_a, Duration::from_secs(10)).await;
        assert_eq!(done_a["status"], "failed", "{done_a}");
        let rec_a_after = mdb::get_assignment(op_a.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec_a_after.phase, AssignmentPhase::Quarantined);
        assert!(
            rec_a_after.hub_cleanup_verified,
            "Hub must still verify A's runner absence on lost reply"
        );
        assert!(
            !rec_a_after.technician_cleanup_verified,
            "lost reply must leave Technician cleanup unverified"
        );

        // Concurrent sibling B finishes cleanly on slot 1!
        {
            let mut gh_st = gh.state.lock().unwrap();
            let rid = rec_b.runner_id.unwrap();
            let rname = rec_b.runner_name.clone().unwrap();
            gh_st
                .repos
                .get_mut(REPO_A_NAME)
                .unwrap()
                .mark_job_completed(5701, 1, 9702, rid, &rname, "success");
            gh_st.enqueue_for_label(
                REPO_A_LABEL,
                job_completed_message(
                    702,
                    972,
                    REPO_A_NAME,
                    "qid-lb",
                    5701,
                    REPO_A_WORKFLOW,
                    "macos-swift-b",
                    rid,
                    &rname,
                    "succeeded",
                ),
            );
        }
        assert!(s.bus.release_order(rec_b.order_id.as_deref().unwrap()));
        let done_b = finished_within(&s, &op_b, Duration::from_secs(10)).await;
        assert_eq!(done_b["status"], "succeeded", "{done_b}");

        let occ_mid = mdb::host_slot_occupancy(MACOS_NATIVE_NODE).await.unwrap();
        assert_eq!(occ_mid.quarantined_slots, 1);
        assert_eq!(occ_mid.free_slot, Some(1));

        // Now run C on slot 1; Technician returns mismatched MacosCleanupEvidence -> quarantines
        // slot 1 too so both slots are quarantined!
        agent.hold(false);
        gh.state.lock().unwrap().enqueue_for_label(
            REPO_A_LABEL,
            job_available_message(
                703,
                vec![(
                    973,
                    REPO_A_NAME,
                    "qid-lc",
                    5701,
                    REPO_A_WORKFLOW,
                    "macos-swift-c",
                    REPO_A_LABEL,
                    MACOS_NATIVE_EVENT,
                )],
            ),
        );
        let (_, bc) = call(
            &s,
            Method::POST,
            "/api/v1/ci/scaleset/macos-native",
            Some(repo_a_body(5701, "macos-swift-c", 9703)),
        )
        .await;
        let op_c = bc["data"]["id"].as_str().unwrap().to_owned();
        let done_c = finished_within(&s, &op_c, Duration::from_secs(10)).await;
        assert_eq!(done_c["status"], "failed", "{done_c}");
        assert_eq!(done_c["error_code"], "ci.runner_exec_failed");

        let rec_c_after = mdb::get_assignment(op_c.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec_c_after.phase, AssignmentPhase::Quarantined);
        assert!(!rec_c_after.technician_cleanup_verified);
        let occ_end = mdb::host_slot_occupancy(MACOS_NATIVE_NODE).await.unwrap();
        assert_eq!(occ_end.quarantined_slots, 2);
        assert_eq!(occ_end.free_slot, None);
        assert_operations_hold_none_of(&all_canaries()).await;
    })
    .await;
}

#[tokio::test]
async fn hub_restart_recovery_cleans_pre_dispatch_and_quarantines_in_flight_without_replay() {
    let gh = SyntheticGitHub::start();
    let set_id_gh = 333i64;
    let runner_id_gh_0 = 7777i64;
    let runner_id_gh_1 = 7778i64;
    let session_id_gh = Uuid::new_v4().to_string();
    {
        let mut st = gh.state.lock().unwrap();
        st.scale_sets.insert(
            set_id_gh,
            MockScaleSet {
                id: set_id_gh,
                repo: REPO_A_NAME.to_owned(),
                name: REPO_A_LABEL.to_owned(),
                runner_group_id: 1,
                deleted: false,
            },
        );
        st.sessions.insert(
            session_id_gh.clone(),
            MockSession {
                scale_set_id: set_id_gh,
                active_token: CANARY_QUEUE_TOKEN.to_owned(),
                deleted: false,
            },
        );
        st.runners.insert(
            runner_id_gh_0,
            MockRunner {
                id: runner_id_gh_0,
                name: "orbit-ci-nick-inflight-0".to_owned(),
                scale_set_id: set_id_gh,
                deleted: false,
            },
        );
        st.runners.insert(
            runner_id_gh_1,
            MockRunner {
                id: runner_id_gh_1,
                name: "orbit-ci-nick-inflight-1".to_owned(),
                scale_set_id: set_id_gh,
                deleted: false,
            },
        );
    }

    let app = build_app(&gh, policy_single_repo(), |_, _, _| {
        panic!("restart recovery must NEVER resend ci.scaleset_run")
    });

    app.scope(async || {
        let s = state(&app).await;
        seed_nick_and_app(&s, Some(MACOS_NATIVE_APPROVED_APP_ID), true).await;
        let now = Utc::now();

        // Seed 1: waiting_slot assignment (zero side effects -> cleans on restart).
        let op_waiting = crate::operations::record(
            MACOS_NATIVE_NODE,
            orbit_gateway_core::operations::kinds::CI_SCALESET_MACOS_NATIVE,
            json!({"run_id": "nick-wait-1", "node": MACOS_NATIVE_NODE}),
        )
        .await
        .unwrap();
        mdb::insert_assignment(
            &NewAssignmentRecord {
                operation_id: op_waiting.id,
                run_id: "nick-wait-1",
                node: MACOS_NATIVE_NODE,
                host_slot: None,
                organization: MACOS_NATIVE_APPROVED_ORGANIZATION,
                organization_id: MACOS_NATIVE_APPROVED_ORGANIZATION_ID,
                installation_id: MACOS_NATIVE_APPROVED_INSTALLATION_ID,
                repository: REPO_A_FULL,
                repository_id: REPO_A_ID,
                scale_set_name: REPO_A_LABEL,
                runner_group_id: 1,
                workflow_path: REPO_A_WORKFLOW,
                git_ref: REPO_A_REF,
                head_sha: REPO_A_SHA,
                workflow_run_id: 5601,
                run_attempt: 1,
                job_name: "macos-swift-c",
                job_id: 9603,
            },
            now,
        )
        .await
        .unwrap();

        // Seed 2 & 3: One shared Scale Set + TWO concurrent in-flight orders on slot 0 and slot 1.
        // Hub MUST remove BOTH runners and tear down the shared session & Scale Set cleanly once,
        // NEVER replay either order, and quarantine BOTH in-flight slots!
        let set_uuid = Uuid::new_v4();
        mdb::insert_set(
            &NewSetRecord {
                id: set_uuid,
                node: MACOS_NATIVE_NODE,
                organization: MACOS_NATIVE_APPROVED_ORGANIZATION,
                organization_id: MACOS_NATIVE_APPROVED_ORGANIZATION_ID,
                installation_id: MACOS_NATIVE_APPROVED_INSTALLATION_ID,
                repository: REPO_A_FULL,
                repository_id: REPO_A_ID,
                scale_set_name: REPO_A_LABEL,
                runner_group_id: 1,
                owner_name: "orbit-gateway-nick-inflight",
            },
            now,
        )
        .await
        .unwrap();
        mdb::record_set_scale_set_id(set_uuid, set_id_gh, now)
            .await
            .unwrap();
        mdb::record_set_session_id(set_uuid, &session_id_gh, now)
            .await
            .unwrap();

        let mut inflight_ops = Vec::new();
        for (slot, run_id, job_name, job_id, runner_id, runner_name) in [
            (
                0u8,
                "nick-inflight-0",
                "macos-swift-a",
                9601i64,
                runner_id_gh_0,
                "orbit-ci-nick-inflight-0",
            ),
            (
                1u8,
                "nick-inflight-1",
                "macos-swift-b",
                9602i64,
                runner_id_gh_1,
                "orbit-ci-nick-inflight-1",
            ),
        ] {
            let op_inflight = crate::operations::record(
                MACOS_NATIVE_NODE,
                orbit_gateway_core::operations::kinds::CI_SCALESET_MACOS_NATIVE,
                json!({"run_id": run_id, "node": MACOS_NATIVE_NODE}),
            )
            .await
            .unwrap();
            mdb::insert_assignment(
                &NewAssignmentRecord {
                    operation_id: op_inflight.id,
                    run_id,
                    node: MACOS_NATIVE_NODE,
                    host_slot: Some(slot),
                    organization: MACOS_NATIVE_APPROVED_ORGANIZATION,
                    organization_id: MACOS_NATIVE_APPROVED_ORGANIZATION_ID,
                    installation_id: MACOS_NATIVE_APPROVED_INSTALLATION_ID,
                    repository: REPO_A_FULL,
                    repository_id: REPO_A_ID,
                    scale_set_name: REPO_A_LABEL,
                    runner_group_id: 1,
                    workflow_path: REPO_A_WORKFLOW,
                    git_ref: REPO_A_REF,
                    head_sha: REPO_A_SHA,
                    workflow_run_id: 5601,
                    run_attempt: 1,
                    job_name,
                    job_id,
                },
                now,
            )
            .await
            .unwrap();
            mdb::bind_assignment_set(op_inflight.id, set_uuid, set_id_gh, now)
                .await
                .unwrap();
            mdb::record_generating_jit(op_inflight.id, runner_name, now)
                .await
                .unwrap();
            mdb::record_dispatching_order(
                op_inflight.id,
                runner_id,
                &format!("{}.ci.scaleset_run.run", op_inflight.id),
                now,
            )
            .await
            .unwrap();
            inflight_ops.push(op_inflight.id);
        }

        // Trigger Gateway startup resume!
        crate::operations::resume(&s).await.unwrap();

        let done_waiting =
            finished_within(&s, &op_waiting.id.to_string(), Duration::from_secs(10)).await;
        assert_eq!(done_waiting["status"], "failed", "{done_waiting}");
        assert_eq!(
            done_waiting["error_code"], "scaleset.interrupted_recovered",
            "{done_waiting}"
        );
        assert_eq!(
            mdb::get_assignment(op_waiting.id)
                .await
                .unwrap()
                .unwrap()
                .phase,
            AssignmentPhase::Cleaned
        );

        for op_id in inflight_ops {
            let done_inflight =
                finished_within(&s, &op_id.to_string(), Duration::from_secs(10)).await;
            assert_eq!(done_inflight["status"], "failed", "{done_inflight}");
            assert_eq!(
                done_inflight["error_code"], "scaleset.quarantined",
                "{done_inflight}"
            );
            let rec = mdb::get_assignment(op_id).await.unwrap().unwrap();
            assert_eq!(rec.phase, AssignmentPhase::Quarantined);
            assert!(rec.hub_cleanup_verified);
            assert!(!rec.technician_cleanup_verified);
        }
        assert_eq!(
            mdb::get_set(set_uuid).await.unwrap().unwrap().phase,
            SetPhase::Cleaned
        );

        // Verify BOTH GitHub runners, shared session, and shared Scale Set were cleaned via
        // repo-only auth, with zero JIT re-minted and zero Technician orders resent!
        {
            let gh_st = gh.state.lock().unwrap();
            assert!(gh_st.runners[&runner_id_gh_0].deleted);
            assert!(gh_st.runners[&runner_id_gh_1].deleted);
            assert!(gh_st.sessions[&session_id_gh].deleted);
            assert!(gh_st.scale_sets[&set_id_gh].deleted);
            assert_eq!(gh_st.jit_configs_minted, 0);
            assert_eq!(gh_st.org_installation_calls, 0);
            assert_eq!(gh_st.org_reg_token_calls, 0);
        }
        assert!(s.bus.agent().unwrap().runs().is_empty());
        assert_operations_hold_none_of(&all_canaries()).await;
    })
    .await;
}
