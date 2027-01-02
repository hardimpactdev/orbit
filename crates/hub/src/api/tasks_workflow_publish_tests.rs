//! The publication of a workflow run: what is admitted, what a crash or an outage leaves to the Hub's own tick, and what
//! is never overwritten.

use std::sync::atomic::AtomicUsize;

use axum::http::{Method, StatusCode};
use chrono::{DateTime, TimeDelta, Utc};
use db::{
    instances as idb,
    schedules::{
        ProjectScheduleRun, WorkflowRun,
        workflow::{Phase, PublishState},
    },
};

use orbit_proto::instance_publish::CHECKOUT_DIRTY;

use super::super::linux_placement::linux_answer;
use super::super::workflow_runs::{
    NODE, SCHEDULES, SECRET, complete, ended, exists, fleet, outcome, post, run, run_now, sql,
};
use super::super::{code, workflow_runs};
use super::*;
use crate::api::instances::schedule_runs::tick;
use crate::api::tests::HubRequests as _;

/// The Project's repository on GitHub, and the checkouts of the runs' Instances in one repository.
struct Repo {
    _scratch: tempfile::TempDir,
    guest: PathBuf,
    remote: PathBuf,
    /// The checkouts have changes that are not committed.
    dirty: AtomicBool,
    /// They get some while a bundle is exported.
    dirty_on_export: AtomicBool,
    /// The agent does not know that it is asked about them.
    outdated: AtomicBool,
}

impl Repo {
    fn new() -> Arc<Self> {
        let scratch = tempfile::tempdir().unwrap();
        let guest = scratch.path().join("guest");
        let remote = scratch.path().join("remote.git");
        for (path, args) in [
            (&guest, &["init", "-qb", "main"][..]),
            (&remote, &["init", "--bare", "-qb", "main"][..]),
        ] {
            std::fs::create_dir(path).unwrap();
            git(path, args);
        }
        let repo = Self {
            _scratch: scratch,
            guest,
            remote,
            dirty: false.into(),
            dirty_on_export: false.into(),
            outdated: false.into(),
        };
        repo.advance("base");
        Arc::new(repo)
    }

    /// A new commit on the default branch.
    fn advance(&self, message: &str) -> String {
        self.push_commit("main", "main", message)
    }

    /// A new commit on local branch `from`, pushed to `to`.
    fn push_commit(&self, from: &str, to: &str, message: &str) -> String {
        if from != "main" || self.head("main").is_some() {
            git(&self.guest, &["checkout", "-q", from]);
        }
        let commit = commit(&self.guest, message);
        self.push(&commit, to);
        commit
    }

    fn push(&self, commit: &str, branch: &str) {
        let refspec = format!("+{commit}:refs/heads/{branch}");
        git(
            &self.guest,
            &["push", "-q", self.remote.to_str().unwrap(), &refspec],
        );
    }

    fn head(&self, branch: &str) -> Option<String> {
        let reference = format!("refs/heads/{branch}");
        let args = ["for-each-ref", "--format=%(objectname)", &reference];
        Some(git(&self.remote, &args)).filter(|head| !head.is_empty())
    }

    fn verify(&self, checkout: &TaskCheckout) -> Result<Value, ActionError> {
        let reference = format!("refs/heads/{}", checkout.branch);
        if git(&self.guest, &["rev-parse", &reference]) == checkout.commit.as_str() {
            return Ok(Value::Null);
        }
        Err(ActionError::coded(HEAD_DRIFT, "The checkout moved."))
    }

    fn order(
        &self,
        nats: &async_nats::Client,
        kind: &str,
        params: &Value,
    ) -> Result<Value, ActionError> {
        assert!(!params.to_string().contains(TOKEN));
        match kind {
            action::INSTANCE_CREATE => {
                let base = self.head("main").unwrap();
                let branch = params["branch"].as_str().unwrap();
                git(&self.guest, &["branch", "-f", branch, &base]);
                let mut answer = linux_answer(kind, params);
                answer["commit"] = json!(base);
                Ok(answer)
            }
            action::INSTANCE_TASK_VERIFY => {
                self.verify(&serde_json::from_value(params.clone()).unwrap())?;
                assert_eq!(params["clean"], true);
                if self.outdated.load(Ordering::SeqCst) {
                    return Ok(Value::Null);
                }
                if self.dirty.load(Ordering::SeqCst) {
                    return Err(ActionError::coded(CHECKOUT_DIRTY, "Not committed."));
                }
                Ok(json!({"clean": true}))
            }
            action::INSTANCE_TASK_EXPORT => {
                let export: Export = serde_json::from_value(params.clone()).unwrap();
                self.verify(&export.checkout)?;
                if self.dirty_on_export.swap(false, Ordering::SeqCst) {
                    self.dirty.store(true, Ordering::SeqCst);
                }
                let bundle = self.guest.join("guest.bundle");
                let source = format!("refs/heads/{}", export.checkout.branch);
                let base = format!("^{}", export.base.as_str());
                let path = bundle.to_str().unwrap();
                git(&self.guest, &["bundle", "create", path, &source, &base]);
                let bytes = std::fs::read(bundle).unwrap();
                let js = async_nats::jetstream::new(nats.clone());
                let bucket = object::out_bucket(orbit_proto::DEFAULT_SUBJECT_PREFIX, NODE);
                let name = export.object.to_string();
                let runtime = tokio::runtime::Handle::current();
                std::thread::spawn(move || {
                    let mut bytes = bytes.as_slice();
                    runtime
                        .block_on(object::write(
                            &js,
                            &bucket,
                            &name,
                            &mut bytes,
                            MAX_BUNDLE_BYTES,
                        ))
                        .unwrap();
                })
                .join()
                .unwrap();
                Ok(Value::Null)
            }
            _ => Ok(linux_answer(kind, params)),
        }
    }
}

/// The pull requests of the repository, with outages.
struct Pulls {
    repo: Arc<Repo>,
    open: Mutex<Vec<Value>>,
    writes: Mutex<Vec<(&'static str, Value)>>,
    down: AtomicBool,
    /// The next write is made, and its answer lost.
    lose_answer: AtomicBool,
    /// A draft stays one, whatever GitHub is asked.
    stays_draft: AtomicBool,
    revoked: AtomicUsize,
}

const BOT: &str = "orbit-acme[bot]";

impl Pulls {
    async fn start(repo: Arc<Repo>) -> (Arc<Self>, String) {
        let pulls = Arc::new(Self {
            repo,
            open: Mutex::default(),
            writes: Mutex::default(),
            down: false.into(),
            lose_answer: false.into(),
            stays_draft: false.into(),
            revoked: 0.into(),
        });
        let router = Router::new()
            .route("/repos/acme/shop/installation", get(installation))
            .route(
                "/app/installations/5/access_tokens",
                axum::routing::post(mint),
            )
            .route("/installation/token", delete(revoke_token))
            .route("/repos/acme/shop/pulls", get(list_pulls).post(open_pull))
            .route("/repos/acme/shop/pulls/{number}", patch(edit_pull))
            .route("/graphql", axum::routing::post(ready_pull))
            .with_state(Arc::clone(&pulls));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (pulls, api)
    }

    fn add(&self, number: u64, branch: &str, login: &str) {
        self.open.lock().unwrap().push(json!({
            "number": number, "node_id": format!("PR_{number}"), "html_url": format!("https://github.com/acme/shop/pull/{number}"),
            "state": "open", "draft": false, "title": "Old", "body": "Old",
            "user": {"login": login, "type": if login == BOT { "Bot" } else { "User" }},
            "head": {"ref": branch, "repo": {"full_name": "acme/shop"}},
            "base": {"ref": "main", "sha": "base", "repo": {"full_name": "acme/shop", "id": 1}},
        }));
    }

    /// `pull` as GitHub shows it now.
    fn view(&self, pull: &Value) -> Value {
        let mut pull = pull.clone();
        pull["head"]["sha"] = json!(self.repo.head(pull["head"]["ref"].as_str().unwrap()));
        pull
    }

    fn answer(&self, pull: &Value) -> Result<Json<Value>, StatusCode> {
        if self.lose_answer.swap(false, Ordering::SeqCst) {
            return Err(StatusCode::BAD_GATEWAY);
        }
        Ok(Json(self.view(pull)))
    }

    fn up(&self) -> Result<(), StatusCode> {
        if self.down.load(Ordering::SeqCst) {
            return Err(StatusCode::BAD_GATEWAY);
        }
        Ok(())
    }

    fn written(&self) -> Vec<&'static str> {
        let writes = self.writes.lock().unwrap();
        writes.iter().map(|(kind, _)| *kind).collect()
    }
}

type Answer = Result<Json<Value>, StatusCode>;

async fn revoke_token(State(pulls): State<Arc<Pulls>>, headers: HeaderMap) -> StatusCode {
    pulls.revoked.fetch_add(1, Ordering::SeqCst);
    revoke(headers).await
}

async fn list_pulls(
    State(pulls): State<Arc<Pulls>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Answer {
    token(&headers);
    pulls.up()?;
    let branch = query["head"].strip_prefix("acme:").unwrap();
    let open = pulls.open.lock().unwrap();
    let found = open.iter().filter(|pull| pull["head"]["ref"] == branch);
    Ok(Json(found.map(|pull| pulls.view(pull)).collect()))
}

async fn open_pull(
    State(pulls): State<Arc<Pulls>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Answer {
    token(&headers);
    assert_eq!(
        (&body["base"], &body["draft"]),
        (&json!("main"), &json!(false))
    );
    let branch = body["head"].as_str().unwrap();
    let number = 41 + pulls.open.lock().unwrap().len() as u64;
    pulls.add(number, branch, BOT);
    pulls.writes.lock().unwrap().push(("open", body));
    let pull = pulls.open.lock().unwrap().last().unwrap().clone();
    pulls.answer(&pull)
}

async fn edit_pull(
    State(pulls): State<Arc<Pulls>>,
    RoutePath(number): RoutePath<u64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Answer {
    token(&headers);
    let pull = {
        let mut open = pulls.open.lock().unwrap();
        let pull = open.iter_mut().find(|pull| pull["number"] == number);
        let pull = pull.unwrap();
        for field in ["title", "body"] {
            if let Some(value) = body.get(field) {
                pull[field] = value.clone();
            }
        }
        pull.clone()
    };
    pulls.writes.lock().unwrap().push(("edit", body));
    pulls.answer(&pull)
}

async fn ready_pull(
    State(pulls): State<Arc<Pulls>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Answer {
    token(&headers);
    let query = body["query"].as_str().unwrap();
    assert!(query.contains("markPullRequestReadyForReview"), "{query}");
    let pull = {
        let mut open = pulls.open.lock().unwrap();
        let mut found = open.iter_mut();
        let pull = found.find(|pull| pull["node_id"] == body["variables"]["id"]);
        let pull = pull.unwrap();
        pull["draft"] = json!(pulls.stays_draft.load(Ordering::SeqCst));
        pulls.view(pull)
    };
    pulls.writes.lock().unwrap().push(("ready", body));
    Ok(Json(json!({"data": {"change": {"pullRequest": {
        "isDraft": pull["draft"], "headRefOid": pull["head"]["sha"],
    }}}})))
}

struct Fixture {
    app: Application,
    repo: Arc<Repo>,
    pulls: Arc<Pulls>,
}

/// A Hub on `nats`, or offline: without NATS no bundle leaves a node, so a run's commit is on its branch only when a test
/// pushes it, as a Hub that stopped right after its push left it.
async fn hub(nats: Option<async_nats::Client>) -> Fixture {
    let repo = Repo::new();
    let (pulls, api) = Pulls::start(Arc::clone(&repo)).await;
    let app = crate::app::testing_mcp_with({
        let repo = Arc::clone(&repo);
        move |state| {
            state.github_api = api.as_str().into();
            state.task_git_remote = Some(repo.remote.clone());
            if let Some(nats) = &nats {
                state.nats = nats.clone();
            }
            let nats = state.nats.clone();
            let agent = bus::fake::Agent::new({
                let (repo, nats) = (Arc::clone(&repo), nats.clone());
                move |kind, params| repo.order(&nats, kind, params)
            });
            state.bus = Arc::new(bus::Bus::new(nats, &state.subject_prefix).with_agent(agent));
        }
    });
    Fixture { app, repo, pulls }
}

impl Fixture {
    async fn fleet(&self) -> TestState {
        let (s, _, default) = fleet(&self.app).await;
        // The fake agent names its buckets by the node's name, as an agent from before the identities does.
        db::node_wire::test_legacy(NODE, None).await;
        let base = self.repo.head("main").unwrap();
        idb::set_seed(default, "seed", &base, Utc::now())
            .await
            .unwrap();
        orbit_hub_test_support::github::store_app(orbit_hub_test_support::github::TEST_KEY).await;
        s
    }

    /// Claims a run of workflow `name` and commits to its Instance. Answers the run, its Instance and the commit.
    async fn worked(&self, s: &TestState, name: &str) -> (String, i64, String) {
        let id = queued(s, name).await;
        let instance = workflow_runs::claimed(s, &id).await;
        git(&self.repo.guest, &["checkout", "-q", &instance.name]);
        let head = commit(&self.repo.guest, &format!("upgrade {id}"));
        (id, instance.id, head)
    }
}

fn branch(name: &str) -> String {
    format!("orbit/{name}")
}

/// A queued run of workflow `name`, whose result goes to [`branch`].
async fn queued(s: &TestState, name: &str) -> String {
    let body = json!({"name": name, "target_kind": "workflow", "spec": {
        "calendar": "daily", "workflow": "upgrade", "timeout_seconds": 1800, "publish_branch": branch(name),
    }});
    let (status, reply) = post(s, SCHEDULES, body).await;
    assert!(
        status == StatusCode::CREATED || status == StatusCode::OK || status == StatusCode::CONFLICT,
        "{reply}"
    );
    let run = run_now(s, name).await;
    assert_eq!(run["status"], "queued", "{run}");
    run["id"].as_str().unwrap().to_owned()
}

fn wanted(head: &str) -> Value {
    json!({"head_commit": head, "pr_title": "Upgrade dependencies", "pr_body": "Two packages."})
}

async fn publish(s: &TestState, id: &str, body: Value) -> (StatusCode, Value) {
    post(s, &format!("/api/v1/schedule-runs/{id}/publish"), body).await
}

/// Asserts that the publication goes on, and answers when the Hub tries again.
async fn owed(id: &str, (status, reply): (StatusCode, Value)) -> DateTime<Utc> {
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
    assert_eq!(code(&reply), "workflow.publish_pending");
    assert_eq!(reply["error"]["details"]["retryable"], true, "{reply}");
    let (open, workflow) = run(id).await;
    assert_eq!(open.status, "running");
    assert_eq!(workflow.lifecycle_phase, Phase::Publishing);
    assert_eq!(workflow.publish_state, Some(PublishState::Pending));
    workflow.publish_next_retry_at.unwrap()
}

/// The workflow of run `id` once try `attempt` ended.
async fn tried(id: &str, attempt: i64, due: DateTime<Utc>) -> WorkflowRun {
    for _ in 0..1000 {
        let (_, workflow) = run(id).await;
        if workflow.publish_attempts == attempt
            && (workflow.lifecycle_phase != Phase::Publishing
                || workflow.publish_next_retry_at.is_some_and(|at| at > due))
        {
            return workflow;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("try {attempt} did not end: {:?}", run(id).await);
}

/// Asserts that `run` published `head` as pull request `number`, and that its Instance is gone.
async fn assert_published(run: &ProjectScheduleRun, head: &str, number: i64) {
    assert_eq!(outcome(run), ("succeeded", None));
    let workflow = run.workflow.as_ref().unwrap();
    assert_eq!(workflow.publish_state, Some(PublishState::Succeeded));
    assert_eq!(workflow.head_commit.as_deref(), Some(head));
    assert_eq!(workflow.pr_number, Some(number));
    let url = format!("https://github.com/acme/shop/pull/{number}");
    assert_eq!(workflow.pr_url, Some(url));
    assert!(!exists(workflow.instance_id.unwrap()).await);
}

/// Asserts that run `id` was refused for good with `refused`, ended `failed` once its Instance was gone, and wrote
/// nothing.
async fn assert_refused(id: &str, (status, reply): (StatusCode, Value), refused: &str) {
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(code(&reply), refused);
    let done = ended(id).await;
    assert_eq!(outcome(&done), ("failed", Some(refused)));
    let workflow = done.workflow.unwrap();
    assert_eq!(workflow.publish_state, Some(PublishState::Failed));
    assert_eq!(workflow.publish_attempts, 1);
    assert!(!exists(workflow.instance_id.unwrap()).await);
}

#[tokio::test]
async fn a_publication_needs_a_claimed_run_with_a_new_commit() {
    let fixture = hub(None).await;
    fixture
        .app
        .scope(async || {
            let s = fixture.fleet().await;
            let base = fixture.repo.head("main").unwrap();
            let id = queued(&s, "upgrade").await;
            let (status, _) = publish(&s, "none", wanted(&base)).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            let (status, reply) = publish(&s, &id, wanted(&base)).await;
            assert_eq!(status, StatusCode::CONFLICT, "{reply}");
            assert_eq!(code(&reply), "workflow.run_unclaimed");

            let instance = workflow_runs::claimed(&s, &id).await;
            let head = "b".repeat(40);
            for (field, value) in [
                ("head_commit", json!(SECRET)),
                ("head_commit", json!("HEAD")),
                ("pr_title", json!("")),
                ("pr_title", json!(format!("{SECRET}\nsecond line"))),
                ("pr_title", json!("x".repeat(257))),
                ("pr_body", json!(" ")),
                ("pr_body", json!(SECRET.repeat(1000))),
                ("pr_body", Value::Null),
                ("branch", json!(SECRET)),
            ] {
                let mut body = wanted(&head);
                body[field] = value;
                let (status, reply) = publish(&s, &id, body).await;
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field}: {reply}");
                assert!(!reply.to_string().contains(SECRET), "{reply}");
            }

            // A grant to the Instance's node is not enough.
            let peer = std::net::Ipv4Addr::new(10, 44, 0, 78);
            db::access::insert_operator_node("laptop", &peer.to_string(), "ios", Utc::now())
                .await
                .unwrap();
            db::access::add_grant("laptop", NODE, Utc::now())
                .await
                .unwrap();
            let path = format!("/api/v1/schedule-runs/{id}/publish");
            let request = fixture.app.request(Method::POST, &path).with_ip(peer);
            let reply = request.json(wanted(&head)).await;
            assert_eq!(reply.status(), StatusCode::FORBIDDEN);
            assert!(reply.text().contains("node_access.required"));

            for (commit, refused) in [
                (&base, "workflow.nothing_to_publish"),
                (&head, HEAD_DRIFT),
            ] {
                let (status, reply) = publish(&s, &id, wanted(commit)).await;
                assert_eq!(status, StatusCode::CONFLICT, "{reply}");
                assert_eq!(code(&reply), refused);
            }
            git(&fixture.repo.guest, &["checkout", "-q", &instance.name]);
            let head = commit(&fixture.repo.guest, "upgrade");
            for (change, undo, refused) in [
                (
                    "UPDATE project_schedule_runs SET publish_branch = NULL WHERE id = ?1",
                    "UPDATE project_schedule_runs SET publish_branch = 'orbit/upgrade' WHERE id = ?1",
                    "workflow.publish_branch_required",
                ),
                (
                    "UPDATE project_schedule_runs SET publish_branch = 'main' WHERE id = ?1",
                    "UPDATE project_schedule_runs SET publish_branch = 'orbit/upgrade' WHERE id = ?1",
                    "workflow.publish_branch_default",
                ),
                (
                    "UPDATE project_schedule_runs SET task_id = 7 WHERE id = ?1",
                    "UPDATE project_schedule_runs SET task_id = NULL WHERE id = ?1",
                    "workflow.run_owned",
                ),
                (
                    "DELETE FROM instance_restricted_guests
                     WHERE instance_id = (SELECT instance_id FROM project_schedule_runs WHERE id = ?1)",
                    "INSERT INTO instance_restricted_guests (instance_id, owner)
                     SELECT instance_id, 'schedule_run' FROM project_schedule_runs WHERE id = ?1",
                    "workflow.instance_unavailable",
                ),
                (
                    "UPDATE project_schedule_runs SET lifecycle_phase = 'handed_off' WHERE id = ?1",
                    "UPDATE project_schedule_runs SET lifecycle_phase = 'running' WHERE id = ?1",
                    "workflow.run_owned",
                ),
                (
                    "UPDATE project_schedule_runs SET lifecycle_phase = 'terminal' WHERE id = ?1",
                    "UPDATE project_schedule_runs SET lifecycle_phase = 'running' WHERE id = ?1",
                    "workflow.run_ended",
                ),
                (
                    "UPDATE project_schedule_runs SET lifecycle_phase = 'cleaning_up' WHERE id = ?1",
                    "UPDATE project_schedule_runs SET lifecycle_phase = 'running' WHERE id = ?1",
                    "workflow.run_ended",
                ),
            ] {
                sql(change, &id).await;
                let (status, reply) = publish(&s, &id, wanted(&head)).await;
                assert_eq!(status, StatusCode::CONFLICT, "{refused}: {reply}");
                assert_eq!(code(&reply), refused);
                sql(undo, &id).await;
            }

            // None of it took the run from its workflow.
            let (_, workflow) = run(&id).await;
            assert_eq!(workflow.lifecycle_phase, Phase::Running);
            assert_eq!(workflow.head_commit, None);
            assert_eq!(fixture.pulls.revoked.load(Ordering::SeqCst), 0);
            assert!(exists(instance.id).await);

            // The deadline ends a run that is not being published.
            let late = "UPDATE project_schedule_runs SET timeout_at = started_at WHERE id = ?1";
            sql(late, &id).await;
            let (status, reply) = publish(&s, &id, wanted(&head)).await;
            assert_eq!(status, StatusCode::CONFLICT, "{reply}");
            assert_eq!(code(&reply), "workflow.run_ended");
            assert_eq!(
                outcome(&ended(&id).await),
                ("failed", Some("workflow.timeout"))
            );
        })
        .await;
}

/// GitHub is away when the caller asks, and the caller never comes back.
#[tokio::test]
async fn the_tick_finishes_a_publication_whose_caller_is_gone() {
    let fixture = hub(None).await;
    fixture
        .app
        .scope(async || {
            let s = fixture.fleet().await;
            let (id, instance, head) = fixture.worked(&s, "upgrade").await;
            fixture.repo.push(&head, "orbit/upgrade");
            fixture.pulls.down.store(true, Ordering::SeqCst);
            let mut body = wanted(&head);
            body["pr_title"] = json!(format!("Upgrade token={SECRET}"));
            body["pr_body"] = json!(format!("Two packages.\n\nGITHUB_TOKEN={SECRET}"));
            let reply = publish(&s, &id, body.clone()).await;
            assert!(!reply.1.to_string().contains(SECRET), "{}", reply.1);
            let next = owed(&id, reply).await;

            // A caller that asks again does not use up the tries, and nothing else takes the run or its Instance.
            assert_eq!(owed(&id, publish(&s, &id, body.clone()).await).await, next);
            let (status, reply) = publish(&s, &id, wanted(&"b".repeat(40))).await;
            assert_eq!(status, StatusCode::CONFLICT, "{reply}");
            assert_eq!(code(&reply), "workflow.run_owned");
            let (status, reply) = complete(&s, &id, json!({"outcome": "cancelled"})).await;
            assert_eq!(status, StatusCode::CONFLICT, "{reply}");
            assert_eq!(code(&reply), "workflow.run_owned");
            tick(&s, next - TimeDelta::seconds(1)).await;
            assert_eq!(run(&id).await.1.publish_attempts, 1);

            // Long past the deadline of the run, GitHub is still away.
            let late = run(&id).await.1.timeout_at.unwrap() + TimeDelta::hours(1);
            tick(&s, late).await;
            let next = tried(&id, 2, late)
                .await
                .publish_next_retry_at
                .unwrap();
            assert!(exists(instance).await);
            assert_eq!(run_now(&s, "upgrade").await["status"], "skipped");

            fixture.pulls.down.store(false, Ordering::SeqCst);
            tick(&s, next).await;
            let done = ended(&id).await;
            assert_published(&done, &head, 41).await;
            assert_eq!(fixture.pulls.written(), ["open"]);
            let opened = fixture.pulls.writes.lock().unwrap()[0].1.clone();
            assert!(!opened.to_string().contains(SECRET), "{opened}");
            assert!(opened["title"].as_str().unwrap().starts_with("Upgrade "));
            assert!(opened["body"].as_str().unwrap().starts_with("Two packages."));
            // Every try gave its token back.
            assert_eq!(fixture.pulls.revoked.load(Ordering::SeqCst), 3);
            for table in [
                "SELECT group_concat(pr_title || pr_body || COALESCE(error, '')) FROM project_schedule_runs",
                "SELECT group_concat(properties) FROM activities",
            ] {
                let stored: Option<String> = db::sql(table).unwrap().scalar().await.unwrap();
                assert!(!stored.unwrap_or_default().contains(SECRET), "{table}");
            }

            // The same request answers the ended run. Another commit cannot use it.
            let (status, again) = publish(&s, &id, body).await;
            assert_eq!(status, StatusCode::OK, "{again}");
            assert_eq!(again["data"]["lifecycle_phase"], "terminal");
            assert_eq!(again["data"]["pr_number"], 41);
            let (status, reply) = publish(&s, &id, wanted(&"b".repeat(40))).await;
            assert_eq!(status, StatusCode::CONFLICT, "{reply}");
            assert_eq!(code(&reply), "workflow.run_ended");
            assert_eq!(run_now(&s, "upgrade").await["status"], "queued");
        })
        .await;
}

/// The tries are bounded, and the run ends only once the node confirmed that its Instance is gone.
#[tokio::test]
async fn a_publication_that_never_succeeds_gives_its_instance_back() {
    let fixture = hub(None).await;
    fixture
        .app
        .scope(async || {
            let s = fixture.fleet().await;
            let (id, instance, head) = fixture.worked(&s, "upgrade").await;
            fixture.pulls.down.store(true, Ordering::SeqCst);
            let mut next = owed(&id, publish(&s, &id, wanted(&head)).await).await;
            let agent = s.bus.agent().unwrap().clone();
            agent.hold_kind(action::INSTANCE_DESTROY);
            for attempt in 2..=8 {
                tick(&s, next).await;
                let workflow = tried(&id, attempt, next).await;
                if attempt < 8 {
                    next = workflow.publish_next_retry_at.unwrap();
                }
            }
            agent.wait_for_held_receipt().await;
            let (open, workflow) = run(&id).await;
            assert_eq!(open.status, "running");
            assert_eq!(workflow.lifecycle_phase, Phase::CleaningUp);
            assert!(exists(instance).await);
            assert_eq!(run_now(&s, "upgrade").await["status"], "skipped");

            s.bus.release_held();
            agent.hold(false);
            let done = ended(&id).await;
            assert_eq!(outcome(&done), ("failed", Some("workflow.publish_failed")));
            assert!(!exists(instance).await);
            assert_eq!(run_now(&s, "upgrade").await["status"], "queued");
            assert_eq!(fixture.pulls.written(), [""; 0]);
        })
        .await;
}

/// What a Hub that stopped in the middle left on GitHub is taken over, and never made twice.
#[tokio::test]
async fn a_crash_in_the_middle_never_opens_a_second_pull_request() {
    const STOPPED: &str = "UPDATE project_schedule_runs SET lifecycle_phase = 'publishing', publish_state = 'pending',
         publish_attempts = 1, head_commit = ?2, pr_title = 'New', pr_body = 'New text' WHERE id = ?1";
    let fixture = hub(None).await;
    fixture
        .app
        .scope(async || {
            let s = fixture.fleet().await;
            let stop = async |id: &str, head: &str| {
                let stopped = db::sql(STOPPED).unwrap().bind(id).bind(head);
                assert_eq!(stopped.update().await.unwrap(), 1);
            };

            // After the push and before the pull request, also when the Project schedule changed since.
            let (id, _, head) = fixture.worked(&s, "pushed").await;
            fixture.repo.push(&head, "orbit/pushed");
            stop(&id, &head).await;
            let edit = json!({"name": "pushed", "target_kind": "workflow", "spec": {
                "calendar": "daily", "workflow": "upgrade", "timeout_seconds": 1800, "publish_branch": "orbit/other",
            }});
            let path = format!("{SCHEDULES}/pushed");
            let (status, reply) = call(&s, Method::PUT, &path, Some(edit)).await;
            assert_eq!(status, StatusCode::OK, "{reply}");
            let (status, reply) = post(&s, &format!("{path}/disable"), json!({})).await;
            assert_eq!(status, StatusCode::OK, "{reply}");
            tick(&s, Utc::now()).await;
            assert_published(&ended(&id).await, &head, 41).await;
            assert_eq!(fixture.pulls.written(), ["open"]);

            // After an update of the branch of an earlier pull request.
            let (id, _, head) = fixture.worked(&s, "updated").await;
            fixture.pulls.add(7, "orbit/updated", BOT);
            fixture.repo.push(&head, "orbit/updated");
            stop(&id, &head).await;
            tick(&s, Utc::now()).await;
            assert_published(&ended(&id).await, &head, 7).await;
            assert_eq!(fixture.pulls.written(), ["open", "edit"]);
            let edited = fixture.pulls.writes.lock().unwrap()[1].1.clone();
            assert_eq!(edited, json!({"body": "New text"}));

            // After the pull request was opened, during the last try there is.
            let (id, _, head) = fixture.worked(&s, "opened").await;
            fixture.repo.push(&head, "orbit/opened");
            fixture.pulls.lose_answer.store(true, Ordering::SeqCst);
            let next = owed(&id, publish(&s, &id, wanted(&head)).await).await;
            assert_eq!(fixture.pulls.written(), ["open", "edit", "open"]);
            let last = "UPDATE project_schedule_runs SET publish_attempts = 8 WHERE id = ?1";
            sql(last, &id).await;
            tick(&s, next).await;
            assert_published(&ended(&id).await, &head, 43).await;
            assert_eq!(fixture.pulls.written(), ["open", "edit", "open", "edit"]);
        })
        .await;
}

/// What is not committed would go with the Instance. So a checkout with other changes is refused before the run is given
/// away, and so is an agent that does not say.
#[tokio::test]
async fn a_checkout_with_other_changes_stays_with_its_workflow() {
    let fixture = hub(None).await;
    fixture
        .app
        .scope(async || {
            let s = fixture.fleet().await;
            let (id, instance, head) = fixture.worked(&s, "upgrade").await;
            for (flag, status, refused) in [
                (&fixture.repo.dirty, StatusCode::CONFLICT, CHECKOUT_DIRTY),
                (
                    &fixture.repo.outdated,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "workflow.checkout_unavailable",
                ),
            ] {
                flag.store(true, Ordering::SeqCst);
                let (answered, reply) = publish(&s, &id, wanted(&head)).await;
                assert_eq!(answered, status, "{reply}");
                assert_eq!(code(&reply), refused);
                let (_, workflow) = run(&id).await;
                assert_eq!(workflow.lifecycle_phase, Phase::Running);
                assert_eq!(workflow.head_commit, None);
                assert!(exists(instance).await);
                flag.store(false, Ordering::SeqCst);
            }
            assert_eq!(fixture.pulls.revoked.load(Ordering::SeqCst), 0);

            fixture.repo.push(&head, "orbit/upgrade");
            let (status, reply) = publish(&s, &id, wanted(&head)).await;
            assert_eq!(status, StatusCode::OK, "{reply}");
            assert_published(&ended(&id).await, &head, 41).await;
        })
        .await;
}

/// Somebody made the grouped pull request a draft. It is ready for review again before the run succeeds.
#[tokio::test]
async fn a_draft_is_never_a_published_run() {
    let fixture = hub(None).await;
    fixture
        .app
        .scope(async || {
            let s = fixture.fleet().await;
            let (id, instance, head) = fixture.worked(&s, "upgrade").await;
            fixture.pulls.add(7, "orbit/upgrade", BOT);
            fixture.pulls.open.lock().unwrap()[0]["draft"] = json!(true);
            fixture.repo.push(&head, "orbit/upgrade");
            fixture.pulls.stays_draft.store(true, Ordering::SeqCst);
            let next = owed(&id, publish(&s, &id, wanted(&head)).await).await;
            assert_eq!(fixture.pulls.written(), ["edit", "ready"]);
            assert_eq!(run(&id).await.1.pr_number, None);
            assert!(exists(instance).await);

            fixture.pulls.stays_draft.store(false, Ordering::SeqCst);
            tick(&s, next).await;
            assert_published(&ended(&id).await, &head, 7).await;
            assert_eq!(fixture.pulls.written(), ["edit", "ready", "edit", "ready"]);
            assert_eq!(fixture.pulls.open.lock().unwrap()[0]["draft"], false);
        })
        .await;
}

/// The pull request was merged or closed and its branch kept: the next run does not take the branch back.
#[tokio::test]
async fn a_branch_that_outlived_its_pull_request_is_not_replaced() {
    let fixture = hub(None).await;
    fixture
        .app
        .scope(async || {
            let s = fixture.fleet().await;
            let (id, _, first) = fixture.worked(&s, "upgrade").await;
            fixture.repo.push(&first, "orbit/upgrade");
            let (status, reply) = publish(&s, &id, wanted(&first)).await;
            assert_eq!(status, StatusCode::OK, "{reply}");
            assert_published(&ended(&id).await, &first, 41).await;

            fixture.pulls.open.lock().unwrap().clear();
            let (id, _, second) = fixture.worked(&s, "upgrade").await;
            let reply = publish(&s, &id, wanted(&second)).await;
            assert_refused(&id, reply, "workflow.publish_branch_conflict").await;
            assert_eq!(fixture.repo.head("orbit/upgrade"), Some(first));
            assert_eq!(fixture.pulls.written(), ["open"]);
        })
        .await;
}

#[tokio::test]
async fn a_branch_that_is_not_the_hubs_is_never_overwritten() {
    let fixture = hub(None).await;
    fixture
        .app
        .scope(async || {
            let s = fixture.fleet().await;
            let base = fixture.repo.head("main").unwrap();
            for case in ["no-pull-request", "human-commit", "human-pull-request"] {
                let (id, _, head) = fixture.worked(&s, case).await;
                let there = if case == "human-pull-request" {
                    &head
                } else {
                    &base
                };
                fixture.repo.push(there, &branch(case));
                match case {
                    "human-commit" => fixture.pulls.add(7, &branch(case), BOT),
                    "human-pull-request" => fixture.pulls.add(8, &branch(case), "octocat"),
                    _ => {}
                }
                let reply = publish(&s, &id, wanted(&head)).await;
                assert_refused(&id, reply, "workflow.publish_branch_conflict").await;
                assert_eq!(fixture.repo.head(&branch(case)).as_ref(), Some(there));
            }

            // The default branch was rewritten after the Instance was made.
            let (id, _, head) = fixture.worked(&s, "stale").await;
            git(&fixture.repo.guest, &["checkout", "-q", "--orphan", "new"]);
            let rewritten = commit(&fixture.repo.guest, "rewritten");
            fixture.repo.push(&rewritten, "main");
            let reply = publish(&s, &id, wanted(&head)).await;
            assert_refused(&id, reply, "workflow.stale_base").await;
            assert_eq!(fixture.repo.head("orbit/stale"), None);
            assert_eq!(fixture.pulls.written(), [""; 0]);
        })
        .await;
}

/// Two runs at once: what one of them pushed is its own until it is published, so the other cannot replace it while the
/// first waits for its next try. A checkout that changes during the export is not pushed.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_run_never_replaces_the_commit_of_another_that_is_not_done() {
    let live = crate::nats_auth::tests::Live::start(&[]).await;
    let fixture = hub(Some(live.hub.clone())).await;
    fixture
        .app
        .scope(async || {
            let s = fixture.fleet().await;
            s.bus.setup().await.unwrap();
            let bucket = object::out_bucket(&s.subject_prefix, NODE);
            crate::objects::bucket(&s.nats, bucket).await.unwrap();
            const BRANCH: &str = "orbit/upgrade";
            let schedule = json!({"name": "upgrade", "target_kind": "workflow", "concurrency": "allow", "spec": {
                "calendar": "daily", "workflow": "upgrade", "timeout_seconds": 1800, "publish_branch": BRANCH,
            }});
            let (status, reply) = post(&s, SCHEDULES, schedule).await;
            assert_eq!(status, StatusCode::CREATED, "{reply}");

            // The checkout changes after the claim. Nothing is pushed, and the Instance stays to correct it.
            let (id, instance, first) = fixture.worked(&s, "upgrade").await;
            fixture.repo.dirty_on_export.store(true, Ordering::SeqCst);
            let reply = publish(&s, &id, wanted(&first)).await;
            assert_eq!(reply.1["error"]["details"]["cause"], CHECKOUT_DIRTY);
            let next = owed(&id, reply).await;
            assert_eq!(fixture.repo.head(BRANCH), None);
            assert!(exists(instance).await);
            fixture.repo.dirty.store(false, Ordering::SeqCst);
            tick(&s, next).await;
            assert_published(&ended(&id).await, &first, 41).await;

            // A pushed, and GitHub's answer to its update was lost.
            let (a, _, pushed) = fixture.worked(&s, "upgrade").await;
            let (b, _, other) = fixture.worked(&s, "upgrade").await;
            fixture.pulls.lose_answer.store(true, Ordering::SeqCst);
            let next = owed(&a, publish(&s, &a, wanted(&pushed)).await).await;
            assert_eq!(fixture.repo.head(BRANCH), Some(pushed.clone()));
            let written = fixture.pulls.written();
            let reply = publish(&s, &b, wanted(&other)).await;
            assert_refused(&b, reply, "workflow.publish_branch_conflict").await;
            assert_eq!(fixture.repo.head(BRANCH), Some(pushed.clone()));
            assert_eq!(fixture.pulls.written(), written);

            tick(&s, next).await;
            assert_published(&ended(&a).await, &pushed, 41).await;

            // The failed run in between does not hide the last commit that was published. A draft is made ready again.
            fixture.pulls.open.lock().unwrap()[0]["draft"] = json!(true);
            let (id, _, last) = fixture.worked(&s, "upgrade").await;
            let (status, reply) = publish(&s, &id, wanted(&last)).await;
            assert_eq!(status, StatusCode::OK, "{reply}");
            assert_published(&ended(&id).await, &last, 41).await;
            assert_eq!(fixture.repo.head(BRANCH), Some(last));
            let open = fixture.pulls.open.lock().unwrap().clone();
            assert_eq!((open.len(), &open[0]["draft"]), (1, &json!(false)));
        })
        .await;
}

/// The whole way: a first run opens the pull request, later ones replace its commit, and a person's commit ends that.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_workflow_runs_share_one_pull_request() {
    let live = crate::nats_auth::tests::Live::start(&[]).await;
    let fixture = hub(Some(live.hub.clone())).await;
    fixture
        .app
        .scope(async || {
            let s = fixture.fleet().await;
            s.bus.setup().await.unwrap();
            let bucket = object::out_bucket(&s.subject_prefix, NODE);
            crate::objects::bucket(&s.nats, bucket).await.unwrap();
            const BRANCH: &str = "orbit/upgrade";

            let (id, _, first) = fixture.worked(&s, "upgrade").await;
            let (status, reply) = publish(&s, &id, wanted(&first)).await;
            assert_eq!(status, StatusCode::OK, "{reply}");
            assert_eq!(reply["data"]["lifecycle_phase"], "cleaning_up");
            assert_eq!(reply["data"]["pr_number"], 41);
            assert_published(&ended(&id).await, &first, 41).await;
            assert_eq!(fixture.repo.head(BRANCH), Some(first.clone()));

            // The next run starts from an advanced default branch, so its commit does not build on the first. GitHub's
            // answer to the update is lost, and the tick takes the pushed commit over.
            fixture.repo.advance("advanced");
            let (id, _, second) = fixture.worked(&s, "upgrade").await;
            fixture.pulls.lose_answer.store(true, Ordering::SeqCst);
            let next = owed(&id, publish(&s, &id, wanted(&second)).await).await;
            assert_eq!(fixture.repo.head(BRANCH), Some(second.clone()));
            tick(&s, next).await;
            assert_published(&ended(&id).await, &second, 41).await;
            assert_eq!(fixture.pulls.written(), ["open", "edit", "edit"]);
            assert_eq!(fixture.pulls.open.lock().unwrap().len(), 1);

            // Someone adds a commit to the pull request.
            let (id, _, third) = fixture.worked(&s, "upgrade").await;
            git(&fixture.repo.guest, &["branch", "human", &second]);
            let human = fixture.repo.push_commit("human", BRANCH, "by hand");
            let reply = publish(&s, &id, wanted(&third)).await;
            assert_refused(&id, reply, "workflow.publish_branch_conflict").await;
            assert_eq!(fixture.repo.head(BRANCH), Some(human));
            assert_eq!(fixture.pulls.written().len(), 3);
        })
        .await;
}

#[path = "tasks_workflow_repair_tests.rs"]
mod repair;
