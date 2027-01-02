use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Path as RoutePath, Query, State},
    http::HeaderMap,
    routing::{delete, get, patch, post},
};
use laravel::Application;
use orbit_hub_projects::github::actions::observe::{ActionsObserver, ORBIT};
use orbit_proto::{
    ActionError, action,
    conn::{Event, Observation, ReceiptFile},
    instance_publish::{Export, HEAD_DRIFT, MAX_BUNDLE_BYTES, TaskCheckout},
    object, rpc,
};
use serde_json::{Value, json};

use super::{
    READY, T, call, command, create_unqueued, last_check, lifecycle_done, ready, settle_check, show,
};
use crate::{AppState, api::tests::TestState, bus, db};

const NODE: &str = "tasks-publish";
const TOKEN: &str = "ghs_publication_fixture";

struct Git {
    scratch: tempfile::TempDir,
    guest: PathBuf,
    remote: PathBuf,
    base: String,
    candidate: String,
    drift: AtomicBool,
    /// Conn Server's answer about the task checkout, while set; otherwise it is clean.
    work: Mutex<Option<Value>>,
}

fn git(at: &Path, args: &[&str]) -> String {
    let output = Command::new("/usr/bin/git")
        .current_dir(at)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn commit(at: &Path, message: &str) -> String {
    git(
        at,
        &[
            "-c",
            "user.name=Task",
            "-c",
            "user.email=task@example.test",
            "commit",
            "-qam",
            message,
            "--allow-empty",
        ],
    );
    git(at, &["rev-parse", "HEAD"])
}

impl Git {
    fn new() -> Arc<Self> {
        let scratch = tempfile::tempdir().unwrap();
        let guest = scratch.path().join("guest");
        let remote = scratch.path().join("remote.git");
        std::fs::create_dir(&guest).unwrap();
        std::fs::create_dir(&remote).unwrap();
        git(&guest, &["init", "-qb", "main"]);
        git(&remote, &["init", "--bare", "-qb", "main"]);
        std::fs::write(guest.join("change.txt"), "base").unwrap();
        git(&guest, &["add", "change.txt"]);
        let base = commit(&guest, "base");
        git(&guest, &["push", remote.to_str().unwrap(), "main"]);
        std::fs::write(guest.join("change.txt"), "reviewed").unwrap();
        let candidate = commit(&guest, "reviewed change");
        Arc::new(Self {
            scratch,
            guest,
            remote,
            base,
            candidate,
            drift: false.into(),
            work: Mutex::default(),
        })
    }

    fn remote_head(&self, branch: &str) -> Option<String> {
        let refs = git(
            &self.remote,
            &[
                "for-each-ref",
                "--format=%(objectname)",
                &format!("refs/heads/{branch}"),
            ],
        );
        (!refs.is_empty()).then_some(refs)
    }

    fn verify(&self, checkout: &TaskCheckout) -> Result<Value, ActionError> {
        assert!(checkout.branch.starts_with("task-"));
        if git(&self.guest, &["rev-parse", "HEAD"]) != checkout.commit.as_str() {
            return Err(ActionError::coded(
                HEAD_DRIFT,
                "The task checkout no longer matches the reviewed branch and commit.",
            ));
        }
        assert_eq!(
            git(&self.guest, &["branch", "--show-current"]),
            checkout.branch
        );
        Ok(Value::Null)
    }

    fn order(
        &self,
        nats: &async_nats::Client,
        kind: &str,
        params: &Value,
    ) -> Result<Value, ActionError> {
        assert!(!params.to_string().contains(TOKEN));
        let id = params["instance_id"].as_i64().unwrap_or_default();
        match kind {
            rpc::kind::TASK_RECEIPT => Ok(crate::api::tests::receipt_answer(params)),
            rpc::kind::TASK_REVIEW_READY => Ok(json!(true)),
            rpc::kind::TASK_TURN => {
                let role = if params["target"]["type"] == "review" {
                    format!("mcp:review:reviewer-{id}")
                } else {
                    format!("agent-{id}")
                };
                Ok(json!({
                    "thread_id": params["target"]["thread_id"].as_str().unwrap_or(&role),
                    "run_id": params["request_id"],
                }))
            }
            rpc::kind::TASK_METRICS => {
                let thread = params["thread_id"].as_str().unwrap();
                Ok(json!({
                    "usage": {"Ok": super::usage_sample(thread, 1, None)},
                    "line_diff": {"Ok": {"threadId": thread, "turns": 1, "files": 1, "additions": 1, "deletions": 0}},
                }))
            }
            action::INSTANCE_CREATE => {
                let branch = params["branch"].as_str().unwrap();
                git(&self.guest, &["checkout", "-qB", branch, &self.candidate]);
                Ok(json!({
                    "container": format!("instance-{id}"), "address": "10.253.0.21",
                    "branch": branch, "commit": self.base, "conn": {"environment_id": format!("publish-env-{id}")},
                    "started": [], "phases": {},
                }))
            }
            action::INSTANCE_CHECK => {
                assert_eq!(params["candidate_commit"], self.candidate);
                Ok(super::check_answer(params, 0, ""))
            }
            action::INSTANCE_TASK_EXPORT => {
                let export: Export = serde_json::from_value(params.clone()).unwrap();
                self.verify(&export.checkout)?;
                assert_eq!(export.base.as_str(), self.base);
                let bundle = self.scratch.path().join("guest.bundle");
                git(
                    &self.guest,
                    &[
                        "bundle",
                        "create",
                        bundle.to_str().unwrap(),
                        &format!("refs/heads/{}", export.checkout.branch),
                        &format!("^{}", export.base.as_str()),
                    ],
                );
                let bytes = std::fs::read(bundle).unwrap();
                let js = async_nats::jetstream::new(nats.clone());
                let bucket = object::out_bucket(orbit_proto::DEFAULT_SUBJECT_PREFIX, NODE);
                let runtime = tokio::runtime::Handle::current();
                std::thread::spawn(move || {
                    runtime.block_on(async move {
                        object::write(
                            &js,
                            &bucket,
                            &export.object.to_string(),
                            &mut bytes.as_slice(),
                            MAX_BUNDLE_BYTES,
                        )
                        .await
                        .unwrap();
                    })
                })
                .join()
                .unwrap();
                Ok(Value::Null)
            }
            action::INSTANCE_TASK_VERIFY => {
                if self.drift.swap(false, Ordering::SeqCst) {
                    commit(&self.guest, "changed after export");
                }
                self.verify(&serde_json::from_value(params.clone()).unwrap())
            }
            // `{}` is no `task.work` reply, so the fake answers Conn Server's clean read of the task checkout.
            rpc::kind::TASK_WORK => {
                let work = self.work.lock().unwrap().clone();
                Ok(work.unwrap_or_else(|| json!({})))
            }
            action::INSTANCE_WAKE => {
                Ok(json!({"wake": "resumed", "restore": "complete", "automatic_sleep": true}))
            }
            action::INSTANCE_DESTROY | action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS => {
                Ok(json!({}))
            }
            // A published task that only waits parks its task instance (`task/park-and-wake`): freeze only.
            action::INSTANCE_SLEEP_FROZEN => Ok(json!({"sleep": "frozen", "plan": "ready"})),
            rpc::kind::TASK_HISTORY => Ok(crate::api::tests::history_answer(params)),
            _ => panic!("unexpected task order {kind}"),
        }
    }
}

struct GitHub {
    git: Arc<Git>,
    pulls: Mutex<HashMap<String, Value>>,
    writes: Mutex<Vec<(&'static str, Value)>>,
}

impl GitHub {
    fn pull(&self, branch: &str, draft: bool) -> Value {
        json!({
            "number": 41, "node_id": "PR_fixture", "html_url": "https://github.com/acme/shop/pull/41",
            "state": "open", "draft": draft, "merged":false,"mergeable":true,"user": {"id":18,"login": "orbit-acme[bot]", "type": "Bot"},
            "head": {"ref": branch, "sha": self.git.remote_head(branch).expect("the branch was pushed first"),
                     "repo": {"full_name": "acme/shop","id":ORBIT.repository_id}},
            "base": {"ref": "main", "sha": self.git.base,
                     "repo": {"full_name": "acme/shop", "id": ORBIT.repository_id}},
        })
    }

    async fn start(git: Arc<Git>) -> (Arc<Self>, String) {
        let github = Arc::new(Self {
            git,
            pulls: Mutex::default(),
            writes: Mutex::default(),
        });
        let router = Router::new()
            .route("/repos/acme/shop/installation", get(installation))
            .route("/app/installations/5/access_tokens", post(mint))
            .route("/installation/token", delete(revoke))
            .route("/repos/acme/shop/pulls", get(list).post(open))
            .route("/repos/acme/shop/pulls/{number}", patch(edit).get(read_pull))
            .route("/users/{login}",get(||async { Json(json!({"id":18,"login":"orbit-acme[bot]","type":"Bot"})) }))
            .route("/repos/acme/shop/rules/branches/main", get(|| async { Json(json!([])) }))
            .route("/repos/acme/shop/branches/main", get(|| async { Json(json!({"protection":{}})) }))
            .route("/repos/acme/shop/commits/{sha}/check-runs",get(|RoutePath(sha):RoutePath<String>|async move{
                Json(json!({"total_count":1,"check_runs":[{"name":"tests","head_sha":sha,"status":"completed","conclusion":"success"}]}))
            }))
            .route("/repos/acme/shop/commits/{sha}/status",get(|RoutePath(sha):RoutePath<String>|async move{
                Json(json!({"sha":sha,"total_count":0,"statuses":[]}))
            }))
            .route("/graphql", post(mark_ready))
            .with_state(Arc::clone(&github));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (github, api)
    }
}

fn token(headers: &HeaderMap) {
    assert_eq!(headers["authorization"], format!("Bearer {TOKEN}"));
}

async fn installation(headers: HeaderMap) -> Json<Value> {
    assert!(
        headers["authorization"]
            .to_str()
            .unwrap()
            .starts_with("Bearer ey")
    );
    Json(
        json!({"id": 5, "app_id": 77, "app_slug": "orbit-acme", "permissions": {"contents": "write", "pull_requests": "write", "checks": "read", "statuses": "read"}}),
    )
}

async fn mint(headers: HeaderMap, Json(body): Json<Value>) -> Json<Value> {
    assert!(
        headers["authorization"]
            .to_str()
            .unwrap()
            .starts_with("Bearer ey")
    );
    // Provisioning also asks for a scoped read token on the node. It has no publication grant.
    assert_eq!(body["repositories"], json!(["shop"]));
    let mut permissions = body["permissions"].clone();
    permissions["metadata"] = json!("read");
    let secret = if permissions["contents"] == "write" {
        TOKEN
    } else {
        "ghs_seed_fixture"
    };
    Json(json!({
        "token": secret, "permissions": permissions,
        "expires_at": (chrono::Utc::now() + chrono::TimeDelta::minutes(55)).to_rfc3339(),
    }))
}

async fn revoke(headers: HeaderMap) -> axum::http::StatusCode {
    token(&headers);
    axum::http::StatusCode::NO_CONTENT
}

async fn list(
    State(github): State<Arc<GitHub>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Json<Value> {
    token(&headers);
    assert_eq!(query["state"], "open");
    let branch = query["head"].strip_prefix("acme:").unwrap();
    Json(json!(
        github
            .pulls
            .lock()
            .unwrap()
            .get(branch)
            .into_iter()
            .collect::<Vec<_>>()
    ))
}

async fn open(
    State(github): State<Arc<GitHub>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    token(&headers);
    assert_eq!(body["base"], "main");
    assert_eq!(body["draft"], true);
    let branch = body["head"].as_str().unwrap();
    let pull = github.pull(branch, true);
    github
        .pulls
        .lock()
        .unwrap()
        .insert(branch.into(), pull.clone());
    github.writes.lock().unwrap().push(("open", body));
    Json(pull)
}

async fn edit(
    State(github): State<Arc<GitHub>>,
    RoutePath(number): RoutePath<u64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    token(&headers);
    assert_eq!(number, 42);
    let pulls = github.pulls.lock().unwrap();
    let pull = pulls
        .values()
        .find(|pull| pull["number"] == number)
        .unwrap()
        .clone();
    github.writes.lock().unwrap().push(("edit", body));
    Json(pull)
}

async fn read_pull(
    State(github): State<Arc<GitHub>>,
    RoutePath(number): RoutePath<u64>,
    headers: HeaderMap,
) -> Json<Value> {
    token(&headers);
    Json(
        github
            .pulls
            .lock()
            .unwrap()
            .values()
            .find(|pull| pull["number"] == number)
            .unwrap()
            .clone(),
    )
}

async fn mark_ready(
    State(github): State<Arc<GitHub>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    token(&headers);
    assert!(
        body["query"]
            .as_str()
            .unwrap()
            .contains("markPullRequestReadyForReview")
    );
    let mut pulls = github.pulls.lock().unwrap();
    let pull = pulls
        .values_mut()
        .find(|pull| pull["node_id"] == body["variables"]["id"])
        .unwrap();
    assert_eq!(pull["draft"], true);
    pull["draft"] = json!(false);
    github.writes.lock().unwrap().push(("ready", body));
    Json(
        json!({"data":{"change":{"pullRequest":{"isDraft":false,"headRefOid":pull["head"]["sha"]}}}}),
    )
}

async fn last_op(kind: &str) -> Option<db::Operation> {
    let id = db::sql("SELECT id FROM operations WHERE kind = ?1 ORDER BY rowid DESC LIMIT 1")
        .unwrap()
        .bind(kind)
        .scalar::<String>()
        .await
        .unwrap()?;
    db::get_operation(id.parse().unwrap()).await.unwrap()
}

async fn checked_task(
    app: &Application,
    s: &TestState,
    project: i64,
    candidate: &str,
    existing: Option<&GitHub>,
) -> (Value, u64, String) {
    let task = create_unqueued(
        s,
        json!({
            "project_id": project, "title": "Fix checkout", "status": "todo", "brief": READY,
            "objectives":command(),
        }),
    )
    .await["id"]
        .clone();
    let (status, start) = call(
        s,
        axum::http::Method::POST,
        &format!("{T}/{task}/start"),
        None,
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED, "{start}");
    assert_eq!(
        lifecycle_done(app, &start["data"], "tasks.provision")
            .await
            .status,
        orbit_extension::OperationStatus::Succeeded
    );
    let instance = show(s, &task).await["instance_id"].as_u64().unwrap();
    let branch = db::instances::get(i64::try_from(instance).unwrap())
        .await
        .unwrap()
        .unwrap()
        .branch
        .unwrap();
    if let Some(github) = existing {
        let git = &github.git;
        let remote = git.remote.to_str().unwrap();
        self::git(&git.guest, &["push", remote, &branch]);
        let mut existing = github.pull(&branch, true);
        existing["number"] = json!(42);
        existing["node_id"] = json!("PR_existing");
        github
            .pulls
            .lock()
            .unwrap()
            .insert(branch.clone(), existing);
    }
    let delivery = json!({"candidate_commit": candidate, "check_results": [], "objective_evidence":[{"id":"tests","evidence":"Verified tests"}],"verification_summary": "Checked checkout"});
    observe(s, instance, "agent", "delivery", delivery).await;
    assert_eq!(
        settle_check(app, last_check().await).await.status,
        db::Status::Succeeded
    );
    let published = publication_result(app, s, &task).await;
    crate::api::tests::task_settled(app, &task).await;
    assert!(
        published["pull_request"]["commit"] == candidate
            || published["attention"]["reason"] == "publish_failed",
        "{published}"
    );
    (task, instance, branch)
}

async fn observe(s: &TestState, instance: u64, role: &str, event: &str, receipt: Value) {
    let turn = s
        .bus
        .agent()
        .unwrap()
        .runs()
        .into_iter()
        .rfind(|run| run.kind == rpc::kind::TASK_TURN && run.params["instance_id"] == instance)
        .unwrap();
    let run = turn.params["request_id"].as_str().unwrap();
    let envelope = Observation {
        instance_id: instance,
        thread_id: format!("{role}-{instance}"),
        event_id: format!("{instance}-{event}"),
        project_id: "fixture".into(),
        delegated: false,
        initial: false,
        occurred_at: chrono::Utc::now(),
        event: Event::TurnFinished { run_id: run.into() },
    };
    crate::api::tests::finish_run(
        NODE,
        &envelope,
        run,
        ReceiptFile::Present(receipt.to_string()),
    )
    .await;
}

fn review(commit: &str, title: &str, body: &str) -> Value {
    json!({"commit": commit, "objective_evidence":[{"id":"tests","evidence":"Verified tests"}],"verdict": "approved", "blocking_findings": [], "title": title, "body": body})
}

async fn publication_result(app: &Application, s: &TestState, task: &Value) -> Value {
    let state = app.resolve::<AppState>().await;
    let mut releases = state.locks.releases(Some(Duration::from_secs(10)));
    loop {
        let task = show(s, task).await;
        if !task["pull_request"].is_null() || task["needs_attention"] == true {
            return task;
        }
        assert!(releases.next().await, "publication did not settle: {task}");
    }
}

/// Waits until task instance `instance` sleeps, after its task parked.
async fn parked(app: &Application, instance: i64) {
    let state = app.resolve::<AppState>().await;
    let mut releases = state.locks.releases(Some(Duration::from_secs(10)));
    while crate::db::instances::get(instance)
        .await
        .unwrap()
        .unwrap()
        .power
        != "asleep"
    {
        assert!(releases.next().await, "the published task did not park");
    }
    let sleep = crate::db::latest_instance_operation(instance, crate::operations::power::SLEEP)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sleep.input["freeze_only"], true);
}

/// Waits until `auto_merge: off` task `task` completes on ready PR publication and its task instance is removed.
async fn completed_and_removed(app: &Application, s: &TestState, task: &Value, instance: i64) {
    let state = app.resolve::<AppState>().await;
    let mut releases = state.locks.releases(Some(Duration::from_secs(10)));
    loop {
        let shown = show(s, task).await;
        let gone = crate::db::instances::get(instance).await.unwrap().is_none();
        if shown["status"] == "completed" && shown["instance_id"].is_null() && gone {
            assert_eq!(shown["merged_at"], Value::Null, "{shown}");
            return;
        }
        assert!(
            releases.next().await,
            "the ready auto_merge: off task did not complete and remove its Instance: {shown}"
        );
    }
}

/// A test Hub on real NATS whose node answers from `git` and whose GitHub is `api`.
fn publishing_app(nats: async_nats::Client, git: Arc<Git>, api: String) -> Application {
    crate::app::testing_mcp_with(move |state| {
        state.github_api = api.as_str().into();
        state.task_git_remote = Some(git.remote.clone());
        state.nats = nats.clone();
        let agent = bus::fake::Agent::new({
            let nats = nats.clone();
            let git = Arc::clone(&git);
            move |kind, params| git.order(&nats, kind, params)
        });
        state.bus = Arc::new(bus::Bus::new(nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

/// Brings the node online with the Project's default Instance, seeded at the base commit.
async fn seeded(app: &Application, s: &TestState, project: i64, git: &Git) {
    s.bus.setup().await.unwrap();
    let state = app.resolve::<AppState>().await;
    crate::objects::bucket(&state.nats, object::out_bucket(&state.subject_prefix, NODE))
        .await
        .unwrap();
    let now = chrono::Utc::now();
    db::insert_node(NODE, "10.44.0.42", &["app-dev".into()], now)
        .await
        .unwrap();
    db::access::set_address(NODE, Some("10.44.0.42"))
        .await
        .unwrap();
    db::set_role(NODE, "app-dev", "active", now).await.unwrap();
    crate::presence::test_seen(NODE, "0.1.0", now)
        .await
        .unwrap();
    db::record_seal_key(NODE, &s.bus.agent().unwrap().seal_key(NODE))
        .await
        .unwrap();
    // The fake agent names its buckets by the node's name, as an agent from before the identities does.
    db::node_wire::test_legacy(NODE, None).await;
    orbit_hub_test_support::github::store_app(orbit_hub_test_support::github::TEST_KEY).await;
    let (status, body) = call(
        s,
        axum::http::Method::PATCH,
        "/api/v1/projects/shop",
        Some(json!({"default_branch":"main"})),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    let seed = db::instances::insert(
        &db::instances::NewInstance {
            project_id: project,
            node: NODE.into(),
            worker_node: None,
            name: "default".into(),
            branch: Some("main".into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: serde_json::Map::new(),
        },
        now,
    )
    .await
    .unwrap();
    db::instances::set_seed(seed.id, &format!("seed-{}", git.base), &git.base, now)
        .await
        .unwrap();
    db::instances::set_status(seed.id, "active", now)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_tasks_publication_publishes_the_checked_draft_before_review() {
    let live = crate::nats_auth::tests::Live::start(&[]).await;
    let git = Git::new();
    let (github, api) = GitHub::start(Arc::clone(&git)).await;
    let app = publishing_app(live.hub.clone(), Arc::clone(&git), api);
    app.scope(async || {
        let (s, project) = ready(&app).await;
        seeded(&app, &s, project, &git).await;

        // The Project still refuses the old publication setting.
        let (status, body) = call(
            &s,
            axum::http::Method::PATCH,
            "/api/v1/projects/shop",
            Some(json!({"task_pr_mode": "pr_when_done"})),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "{body}"
        );

        let (task, instance, branch) = checked_task(&app, &s, project, &git.candidate, None).await;
        observe(
            &s,
            instance,
            "mcp:review:reviewer",
            "wrong-commit",
            review(&git.base, "Wrong", "Wrong"),
        )
        .await;
        assert_eq!(
            last_op("tasks.sync").await.unwrap().status,
            db::Status::Succeeded
        );
        assert_eq!(
            git.remote_head(&branch).as_deref(),
            Some(git.candidate.as_str())
        );
        assert_eq!(github.pulls.lock().unwrap()[&branch]["draft"], true);
        assert_eq!(github.writes.lock().unwrap().len(), 1);
        observe(
            &s,
            instance,
            "mcp:review:reviewer",
            "approved",
            review(
                &git.candidate,
                "Reviewed title",
                "Reviewed body\n\n- Evidence",
            ),
        )
        .await;
        let published = publication_result(&app, &s, &task).await;
        assert_eq!(published["pull_request"]["number"], 41, "{published}");
        assert_eq!(published["pull_request"]["commit"], git.candidate);
        // The committed publication asked the Actions observer for the published head.
        let observer = app.resolve::<ActionsObserver>().await;
        assert!(observer.wants(ORBIT.repository_id, &git.candidate));
        assert_eq!(
            git.remote_head(&branch).as_deref(),
            Some(git.candidate.as_str())
        );
        for kind in ["tasks.sync", "tasks.publish", "tasks.pr_ready"] {
            assert_eq!(last_op(kind).await.unwrap().status, db::Status::Succeeded);
        }
        // `auto_merge: off` completes immediately once the ready pull request is published and removes its Instance.
        completed_and_removed(&app, &s, &task, i64::try_from(instance).unwrap()).await;
        assert_eq!(
            last_op("tasks.complete").await.unwrap().status,
            db::Status::Succeeded
        );

        // A previously opened draft on the task branch is updated in place.
        let (adopted, instance, branch) =
            checked_task(&app, &s, project, &git.candidate, Some(&github)).await;
        assert_eq!(github.pulls.lock().unwrap()[&branch]["draft"], true);
        observe(
            &s,
            instance,
            "mcp:review:reviewer",
            "approved",
            review(&git.candidate, "Edited title", "Edited body"),
        )
        .await;
        let published = publication_result(&app, &s, &adopted).await;
        assert_eq!(published["pull_request"]["number"], 42, "{published}");
        assert_eq!(published["pull_request"]["commit"], git.candidate);
        // Once promoted to ready on `auto_merge: off`, it completes and tears down; nothing publishes the same commit again.
        let synced = last_op("tasks.sync").await.unwrap().id;
        completed_and_removed(&app, &s, &adopted, i64::try_from(instance).unwrap()).await;
        assert_eq!(last_op("tasks.sync").await.unwrap().id, synced);
        assert_eq!(show(&s, &adopted).await["status"], "completed");
        assert_eq!(show(&s, &adopted).await["pull_request"]["number"], 42);

        git.drift.store(true, Ordering::SeqCst);
        let (drifted, instance, branch) =
            checked_task(&app, &s, project, &git.candidate, None).await;
        assert!(
            !s.bus
                .agent()
                .unwrap()
                .runs()
                .iter()
                .any(|order| order.kind == rpc::kind::TASK_TURN
                    && order.params["instance_id"] == instance
                    && order.params["target"]["type"] == "review")
        );
        let failed = publication_result(&app, &s, &drifted).await;
        assert_eq!(failed["attention"]["reason"], "publish_failed");
        assert_eq!(
            last_op("tasks.sync").await.unwrap().status,
            db::Status::Succeeded
        );
        let refused = last_op("tasks.publish").await.unwrap();
        assert_eq!(refused.status, db::Status::Failed);
        assert_eq!(refused.error_code.as_deref(), Some(HEAD_DRIFT));
        assert!(git.remote_head(&branch).is_none());
        assert!(failed["pull_request"].is_null());
        assert!(
            !std::fs::read_to_string(git.guest.join(".git/config"))
                .unwrap()
                .contains(TOKEN)
        );
        assert!(!git.guest.join(".git-credentials").exists());

        let writes = github.writes.lock().unwrap();
        assert_eq!(
            writes.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
            ["open", "ready", "edit", "ready"]
        );
        assert_eq!(writes[0].1["title"], "Fix checkout");
        assert!(
            writes[0].1["body"]
                .as_str()
                .unwrap()
                .contains(&git.candidate)
        );
        assert_eq!(writes[1].1["variables"]["id"], "PR_fixture");
        assert!(writes[2].1.get("title").is_none());
        assert!(
            writes[2].1["body"]
                .as_str()
                .unwrap()
                .contains(&git.candidate)
        );
        assert_eq!(writes[3].1["variables"]["id"], "PR_existing");
    })
    .await;
}

/// A parked task whose only work is commits that were never published: `task:cancel` wakes it, exports the branch with real
/// Git, proves the bundle, stores it and only then removes the Instance. What it stored gives the work back in a fresh
/// clone, and nothing reached the repository.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_cancelled_task_gives_its_unpublished_commits_back() {
    let live = crate::nats_auth::tests::Live::start(&[]).await;
    let git = Git::new();
    let (_github, api) = GitHub::start(Arc::clone(&git)).await;
    let app = publishing_app(live.hub.clone(), Arc::clone(&git), api);
    app.scope(async || {
        let (s, project) = ready(&app).await;
        seeded(&app, &s, project, &git).await;
        // The publication fails, because the checkout moved on: the task has no pull request and parks.
        git.drift.store(true, Ordering::SeqCst);
        let (task, instance, branch) = checked_task(&app, &s, project, &git.candidate, None).await;
        parked(&app, i64::try_from(instance).unwrap()).await;
        std::fs::write(git.guest.join("change.txt"), "never published").unwrap();
        let head = commit(&git.guest, "unpublished work");
        *git.work.lock().unwrap() = Some(json!({
            "readAt": "2026-12-28T10:00:00.000Z", "state": "dirty", "truncated": false,
            "checkouts": [{
                "path": orbit_proto::INSTANCE_WORKSPACE, "projectId": "p1", "threadIds": [], "reason": null,
                "work": {
                    "state": "dirty", "branch": branch, "headCommit": head, "hasRemote": true,
                    "hasUpstream": false, "aheadOfUpstream": 0, "behindUpstream": 0, "stashes": 0,
                    "unpushed": {"count": 3, "head": 3, "branches": [{"name": branch, "count": 3}],
                                 "commits": [], "truncated": false},
                    "uncommitted": {"files": 0, "insertions": 0, "deletions": 0, "paths": [],
                                    "truncated": false, "exact": true}
                }
            }]
        }));

        let path = format!("{T}/{task}/cancel");
        let (status, cancel) = call(&s, axum::http::Method::POST, &path, None).await;
        assert_eq!(status, axum::http::StatusCode::ACCEPTED, "{cancel}");
        let state = app.resolve::<AppState>().await;
        let mut releases = state.locks.releases(Some(Duration::from_secs(30)));
        loop {
            let shown = show(&s, &task).await;
            if shown["status"] == "cancelled" {
                break;
            }
            assert!(shown["needs_attention"] != "unsaved_work", "{shown}");
            assert!(releases.next().await, "the cancel did not settle: {shown}");
        }
        let removed = s.bus.agent().unwrap().runs();
        assert!(removed.iter().any(|run| run.kind == action::INSTANCE_DESTROY));
        // Only the default branch is on the remote, at the commit it had.
        assert!(git.remote_head(&branch).is_none());
        assert_eq!(git.remote_head("main").as_deref(), Some(git.base.as_str()));

        // The resumed cancel's Operation names the bundle.
        let result = last_op("tasks.cancel").await.unwrap().result.unwrap();
        let kept = &result["recovery_bundles"][0];
        assert_eq!(kept["head_commit"], head, "{result}");
        assert_eq!(kept["base_commit"], git.base);
        std::fs::remove_dir_all(&git.guest).unwrap();
        let answer = crate::api::tests::HubRequests::request(
            &s.app,
            axum::http::Method::GET,
            kept["download"].as_str().unwrap(),
        )
        .await;
        assert_eq!(answer.status(), axum::http::StatusCode::OK);
        let folder = git.scratch.path();
        std::fs::write(folder.join("task.bundle"), answer.bytes()).unwrap();
        self::git(folder, &["clone", "-q", git.remote.to_str().unwrap(), "restored"]);
        let restored = folder.join("restored");
        let refspec = format!("{branch}:recovered/{branch}");
        self::git(&restored, &["fetch", "-q", "../task.bundle", &refspec]);
        self::git(&restored, &["switch", "-q", &format!("recovered/{branch}")]);
        assert_eq!(self::git(&restored, &["rev-parse", "HEAD"]), head);
        assert_eq!(
            std::fs::read_to_string(restored.join("change.txt")).unwrap(),
            "never published"
        );
    })
    .await;
}

#[path = "tasks_workflow_publish_tests.rs"]
mod workflow_publish;
