use orbit_hub_test_support::github::{TEST_KEY, store_app, store_app_with_secret};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, header::AUTHORIZATION},
    routing::{get, post},
};
use chrono::{TimeDelta, Utc};
use orbit_extension::{
    Host, HostResult,
    task_merge::{TaskMergePolicy, TaskMergeQueue},
};
use orbit_proto::{
    ActionError, action,
    conn::{Event, Observation, ReceiptFile},
    rpc,
};

use super::*;
use crate::{
    api::tests::{SERVING_NODE, assert_operations_hold_none_of, record_serving},
    bus,
    db::{self, instances},
};

#[path = "tasks_merge/actions.rs"]
mod actions;

#[path = "tasks_merge/webhook.rs"]
mod webhook;

#[path = "tasks_merge/conflict.rs"]
mod conflict;

#[path = "tasks_merge/reconcile.rs"]
mod reconcile;

#[path = "tasks_merge/cancel.rs"]
mod cancel;

#[path = "tasks_merge/red_ci.rs"]
mod red_ci;

#[path = "tasks_merge/merge_queue.rs"]
mod merge_queue;

#[path = "tasks_merge/base_updates.rs"]
mod base_updates;

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MOVED: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const PENDING: &str = "cccccccccccccccccccccccccccccccccccccccc";
const WRONG_CHECK: &str = "dddddddddddddddddddddddddddddddddddddddd";
const BRANCH: &str = "task-1-d3b88a7cb0954fe7adfe94c539c4aec2";
const TOKEN: &str = "ghs_tasks_merge";
/// The merge-queue token GitHub mints once [`TOKEN`] is revoked.
const REFRESHED: &str = "ghs_tasks_merge_refreshed";
const READ_TOKEN: &str = "ghs_tasks_read";
const BASE: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
/// A synthetic merge group commit.
const GROUP: &str = "ffffffffffffffffffffffffffffffffffffffff";
const ACTIONS_TOKEN: &str = "ghs_tasks_actions";
/// The token that may only run failed jobs again.
const RERUN_TOKEN: &str = "ghs_tasks_actions_rerun";
/// The trees `.github` and `.github/workflows` of the head whose root tree was read last.
const GITHUB_TREE: &str = "1111111111111111111111111111111111111111";
const WORKFLOWS_TREE: &str = "2222222222222222222222222222222222222222";
/// The first job ID the fixture gives a run with a log.
const JOB: u64 = 9000;
const BUILD_NODE: &str = "factory-build";

/// A GitHub Actions run as `(name, status, conclusion)`.
type ActionsRun = (&'static str, &'static str, Option<&'static str>);

#[derive(Default)]
struct GitHub {
    pulls: HashMap<u64, Value>,
    queued: Vec<u64>,
    /// Every pull request GitHub was asked to queue, in order, also one Orbit took out again.
    enqueues: Vec<u64>,
    moved_green: bool,
    failing_ci: bool,
    /// GitHub refuses each dequeue while set.
    dequeue_fails: bool,
    /// GitHub Actions runs on every head, as `(name, status, conclusion)`, after the fixture's own run.
    actions: Vec<ActionsRun>,
    /// Classic branch protection checks.
    required_checks: Vec<Value>,
    /// Jobs with logs belong to run 7 unless overridden here.
    workflow_runs: HashMap<&'static str, u64>,
    ci_reads: usize,
    /// Pause a single CI response while another callback commits a result.
    pause_checks: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    check_apps: HashMap<&'static str, Value>,
    /// Raw pages for malformed responses and checks from other Apps.
    check_page: Option<Value>,
    status_page: Option<Value>,
    /// GitHub reports no check run and no commit status on a pull request's head while set.
    silent: bool,
    /// The files in `.github/workflows` by head. A head without any has no `.github` either.
    workflows: HashMap<String, Vec<&'static str>>,
    /// How GitHub answers the root tree of a head, in place of the live one.
    root_tree: Option<(StatusCode, Value)>,
    /// The head whose root tree was read last.
    tree_head: String,
    /// What changes once, right after the read of a head's root tree, which is the last read of its CI.
    after_tree: Option<fn(&mut GitHub)>,
    /// A push between reconciliation and the admission read under the task lock.
    push_after_checks: Option<&'static str>,
    queue_reply: Option<Value>,
    ready_calls: usize,
    /// The live tip of `main`, when it moved past [`BASE`].
    tip: Option<&'static str>,
    /// Submitted reviews by pull request number.
    reviews: HashMap<u64, Value>,
    /// GitHub Actions runs on [`BASE`] and [`GROUP`], which have none of [`GitHub::actions`].
    commits: HashMap<&'static str, Vec<ActionsRun>>,
    /// Job logs by check name: a run whose name has one reports a job. `Err` is the status GitHub answers instead.
    logs: BTreeMap<&'static str, Result<String, u16>>,
    /// GitHub fails each read of [`BASE`]'s check runs while set.
    base_fails: bool,
    /// Every request GitHub answered, as `METHOD /path`.
    requests: Vec<String>,
    /// Tokens GitHub refuses with `401`.
    revoked: Vec<&'static str>,
    /// GitHub answers each pull request read with `500` while set, as during an outage.
    pull_fails: bool,
    /// GitHub fails each edit of a pull request's text while set.
    text_fails: bool,
    /// Pull requests GitHub answers with `404`.
    gone: Vec<u64>,
    /// Every pull request GitHub closed, in order.
    closed: Vec<u64>,
    /// GitHub merges the pull request just before Orbit's close reaches it, so the close is refused with `422`.
    merge_on_close: bool,
    /// The base branch has no GitHub merge queue while set: GitHub refuses each enqueue.
    no_merge_queue: bool,
    merges: Vec<(u64, String)>,
    /// Real commits of a [`base_updates::Remote`], each with its CI state: `success`, `pending` or `failure`.
    known: HashMap<&'static str, &'static str>,
    /// The head Actions run 7 and its job ran on, when it is not [`MOVED`].
    run_head: Option<&'static str>,
    merge_status: StatusCode,
    break_merge_response: bool,
    enqueue_error: Option<Value>,
    /// GitHub queues the pull request but its answer names no entry, so Orbit cannot tell.
    enqueue_unclear: bool,
    /// Each queue request is lost on its way: GitHub changes nothing and Orbit gets no usable answer.
    enqueue_lost: bool,
    /// How GitHub answers the rules of the base branch, in place of the live ones.
    rules: Option<(StatusCode, String)>,
    /// How GitHub answers the base branch's own protection, in place of [`GitHub::required_checks`].
    protection: Option<(StatusCode, String)>,
    /// Parts of the answer to a `QueueTarget` read, by JSON pointer below `data`.
    target_patch: Vec<(&'static str, Value)>,
    target_reads: usize,
    /// The queue events of each pull request, oldest first, as `QueueTarget` answers them.
    timeline: HashMap<u64, Vec<Value>>,
    /// Explicit draft timeline events (`ConvertToDraftEvent` / `ReadyForReviewEvent`) for `DraftOrigin`.
    draft_events: HashMap<u64, Vec<Value>>,
    /// Pull requests opened directly as drafts (empty `DraftOrigin` timeline rather than simulated human redraft).
    opened_as_draft: std::collections::HashSet<u64>,
    /// Pauses this `QueueTarget` read, counted from one, while a test changes GitHub or the Hub.
    pause_target: Option<(
        usize,
        Moment,
        Arc<tokio::sync::Notify>,
        Arc<tokio::sync::Notify>,
    )>,
    /// The published head's workflow run and those of other work.
    ci: actions::Actions,
}

impl GitHub {
    /// Adds a queue event of pull request `number` after its others.
    fn queue_event(&mut self, number: u64, mut event: Value) {
        let events = self.timeline.entry(number).or_default();
        event["id"] = json!(format!("QE_{number}_{}", events.len()));
        events.push(event);
    }

    /// Takes pull request `number` out of the queue as GitHub itself does, naming `reason` and `head` in its timeline.
    fn evict(&mut self, number: u64, reason: Option<&str>, head: Option<&str>) {
        self.queued.retain(|&queued| queued != number);
        self.queue_event(
            number,
            json!({"__typename": "RemovedFromMergeQueueEvent", "reason": reason,
                "beforeCommit": head.map(|head| json!({"oid": head}))}),
        );
    }
}

/// Whether a paused read answers what GitHub showed before the change or after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Moment {
    AnsweredBefore,
    AnsweredAfter,
}

type MockGitHub = Arc<Mutex<GitHub>>;

fn app() -> Application {
    merge_app(MockGitHub::default())
}

fn merge_app(github: MockGitHub) -> Application {
    merge_app_with(github, node_order, None)
}

fn merge_app_with(
    github: MockGitHub,
    node_order: fn(&str, &Value) -> Result<Value, ActionError>,
    reviewers: Option<&'static str>,
) -> Application {
    merge_app_on(github, node_order, reviewers, None)
}

/// [`merge_app_with`] whose Hub fetches and pushes at the Git repository `remote` in place of GitHub's.
fn merge_app_on(
    github: MockGitHub,
    node_order: fn(&str, &Value) -> Result<Value, ActionError>,
    reviewers: Option<&'static str>,
    remote: Option<std::path::PathBuf>,
) -> Application {
    let api = serve(github);
    let builder = crate::app::testing_builder(move |state| {
        state.github_api = api.clone().into();
        state.task_git_remote.clone_from(&remote);
        state.bus = Arc::new(
            bus::Bus::new(state.nats.clone(), &state.subject_prefix)
                .with_agent(bus::fake::Agent::new(node_order)),
        );
    });
    crate::app::testing_mcp_from(builder.with_envs(
        reviewers.map(|value| (orbit_extension::task_merge::TRUSTED_REVIEWERS_ENV, value)),
    ))
}

/// [`merge_app`] on the SQLite file `path`: two of them in turn are a Hub and the same Hub after a restart.
fn merge_app_at(github: MockGitHub, path: &std::path::Path, key: &str) -> Application {
    let api = serve(github);
    crate::app::testing_mcp_from(crate::app::testing_on_builder(
        path,
        key,
        bus::fake::Agent::new(node_order),
        Arc::default(),
        move |state| state.github_api = api.clone().into(),
    ))
}

/// Serves `github` and answers its URL.
fn serve(github: MockGitHub) -> String {
    let repo = Router::new()
        .route(
            "/installation",
            get(|headers: HeaderMap| async move {
                app_auth(&headers);
                Json(json!({"id": 5, "app_id": 77, "app_slug": "orbit-acme"}))
            }),
        )
        .route("/pulls", get(open_pulls))
        .route("/pulls/{number}", get(pull).patch(close_pull))
        .route("/pulls/{number}/files", get(actions::files))
        .route("/git/commits/{sha}", get(actions::commit))
        .route("/git/trees/{sha}", get(git_tree))
        .route("/pulls/{number}/reviews", get(pull_reviews))
        .route("/pulls/{number}/merge", axum::routing::put(merge_pull))
        .route(
            "/branches/{branch}",
            get(|State(github): State<MockGitHub>| async move {
                use axum::response::IntoResponse as _;
                let github = github.lock().unwrap();
                if let Some(answer) = github.protection.clone() {
                    return answer.into_response();
                }
                Json(json!({"protection": {
                    "required_status_checks": {"checks": github.required_checks}
                }}))
                .into_response()
            }),
        )
        .route("/commits/{reference}", get(tip))
        .route("/commits/{sha}/check-runs", get(checks))
        .route("/commits/{sha}/status", get(statuses));
    let routes = Router::new()
        .nest(
            "/repos/acme/probe-project",
            repo.clone().route(
                "/rules/branches/{branch}",
                get(|github, headers| branch_rules(github, headers, json!([]))),
            ),
        )
        .nest(
            "/repos/hardimpactdev/orbit",
            repo.route(
                "/rules/branches/main",
                get(|github, headers| branch_rules(github, headers, orbit_ruleset())),
            ),
        )
        .route("/app/installations/5/access_tokens", post(mint))
        .route(
            "/installation/token",
            axum::routing::delete(|| async { StatusCode::NO_CONTENT }),
        )
        .route("/users/{login}", get(bot))
        .route("/graphql", post(graphql))
        .route(
            "/repositories/1",
            get(|headers: HeaderMap| async move {
                assert_eq!(headers[AUTHORIZATION], format!("Bearer {ACTIONS_TOKEN}"));
                Json(json!({"id": 1, "full_name": "acme/probe-project"}))
            }),
        )
        .nest("/repositories/1/actions", actions::routes())
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&github),
            record_request,
        ))
        .with_state(github);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    api
}

async fn record_request(
    State(github): State<MockGitHub>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    let line = format!("{} {}", request.method(), request.uri().path());
    let token = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    let revoked = {
        let mut github = github.lock().unwrap();
        github.requests.push(line);
        token.is_some_and(|token| github.revoked.contains(&token))
    };
    if revoked {
        let refused = Json(json!({"message": "Bad credentials"}));
        return (axum::http::StatusCode::UNAUTHORIZED, refused).into_response();
    }
    next.run(request).await
}

/// The requests GitHub answered since the last call.
fn requests(github: &MockGitHub) -> Vec<String> {
    std::mem::take(&mut github.lock().unwrap().requests)
}

fn app_auth(headers: &HeaderMap) {
    assert!(
        headers[AUTHORIZATION]
            .to_str()
            .unwrap()
            .starts_with("Bearer ey")
    );
}

fn token_auth(headers: &HeaderMap) {
    let token = headers[AUTHORIZATION].to_str().unwrap();
    assert!(
        [TOKEN, REFRESHED]
            .map(|token| format!("Bearer {token}"))
            .contains(&token.to_owned()),
        "{token}"
    );
}

async fn mint(
    State(github): State<MockGitHub>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    app_auth(&headers);
    if let Some(ids) = body.get("repository_ids") {
        assert_eq!(ids, &json!([1]));
        let level = body["permissions"]["actions"].as_str().unwrap();
        assert_eq!(body["permissions"], json!({"actions": level}));
        if level == "write" && github.lock().unwrap().ci.read_only {
            let refused = json!({"message": "The permissions requested are not granted to this installation."});
            return Err((StatusCode::UNPROCESSABLE_ENTITY, Json(refused)));
        }
        let token = if level == "write" {
            RERUN_TOKEN
        } else {
            ACTIONS_TOKEN
        };
        return Ok(Json(json!({
            "token": token, "permissions": {"actions": level, "metadata": "read"},
            "repositories": [{"id": 1}],
            "expires_at": (Utc::now() + TimeDelta::minutes(55)).to_rfc3339()
        })));
    }
    assert!([json!(["probe-project"]), json!(["orbit"])].contains(&body["repositories"]));
    let permissions = &body["permissions"];
    let token = if permissions["contents"] == "read" {
        READ_TOKEN
    } else if permissions == &json!({"contents": "write", "pull_requests": "write"}) {
        TOKEN
    } else {
        assert_eq!(
            permissions,
            &json!({
                "checks": "read", "contents": "write", "pull_requests": "write", "statuses": "read"
            })
        );
        if github.lock().unwrap().revoked.contains(&TOKEN) {
            REFRESHED
        } else {
            TOKEN
        }
    };
    Ok(Json(json!({
        "token": token, "permissions": permissions,
        "expires_at": (Utc::now() + TimeDelta::minutes(55)).to_rfc3339()
    })))
}

fn app_bot() -> Value {
    json!({"id": 18, "login": "orbit-acme[bot]", "type": "Bot"})
}

async fn bot(Path(login): Path<String>, headers: HeaderMap) -> Json<Value> {
    token_auth(&headers);
    assert_eq!(login, "orbit-acme[bot]");
    Json(app_bot())
}

fn pull_json(number: u64, branch: &str) -> Value {
    let repo = json!({"id": 1, "full_name": "acme/probe-project"});
    json!({
        "number": number, "node_id": format!("PR_{number}"), "user": app_bot(),
        "html_url": format!("https://github.com/acme/probe-project/pull/{number}"),
        "head": {"sha": HEAD, "ref": branch, "repo": repo},
        "base": {"sha": BASE, "ref": "main", "repo": repo},
        "state": "open", "draft": false, "merged": false, "mergeable": null
    })
}

async fn pull(
    State(github): State<MockGitHub>,
    Path(number): Path<u64>,
    headers: HeaderMap,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    token_auth(&headers);
    if github.lock().unwrap().pull_fails {
        let failed = Json(json!({"message": "Server Error"}));
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, failed).into_response();
    }
    if github.lock().unwrap().gone.contains(&number) {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }
    {
        let github = github.lock().unwrap();
        let files = actions::changed(&github, number);
        let peer = github
            .ci
            .peers
            .iter()
            .any(|peer| peer.pull_request == Some(number));
        if let Some(mut pull) = github.pulls.get(&number).cloned().or_else(|| {
            let mut pull = peer.then(|| pull_json(number, "other-work"))?;
            pull["head"]["sha"] = json!(actions::PEER_HEAD);
            Some(pull)
        }) {
            pull["changed_files"] = json!(files.len());
            return Json(pull).into_response();
        }
    }
    let mut pr = pull_json(number, BRANCH);
    match number {
        42 | 49 => {}
        43 => pr["head"]["sha"] = json!(MOVED),
        44 => pr["user"] = json!({"id": 19, "login": "alice", "type": "User"}),
        45 => pr["head"]["ref"] = json!("other-branch"),
        46 => pr["head"]["repo"] = json!({"id": 2, "full_name": "alice/probe-project"}),
        47 => pr["head"]["sha"] = json!(PENDING),
        48 => pr["head"]["sha"] = json!(WRONG_CHECK),
        50 => pr["user"]["id"] = json!(19),
        _ => panic!("unexpected pull request {number}"),
    }
    Json(pr).into_response()
}

/// A patch changes only the supplied text fields. Closing a merged pull request returns `422`.
async fn close_pull(
    State(github): State<MockGitHub>,
    Path(number): Path<u64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> axum::response::Response {
    use axum::http::StatusCode as Status;
    use axum::response::IntoResponse as _;
    token_auth(&headers);
    if body.get("title").is_some() || body.get("body").is_some() {
        let mut github = github.lock().unwrap();
        if github.text_fails {
            return Status::INTERNAL_SERVER_ERROR.into_response();
        }
        let pull = github.pulls.get_mut(&number).unwrap();
        for field in ["title", "body"] {
            if let Some(value) = body.get(field) {
                pull[field] = value.clone();
            }
        }
        return Json(pull.clone()).into_response();
    }
    assert_eq!(body, json!({"state": "closed"}));
    let mut github = github.lock().unwrap();
    if github.pull_fails {
        return Status::INTERNAL_SERVER_ERROR.into_response();
    }
    if github.gone.contains(&number) {
        return Status::NOT_FOUND.into_response();
    }
    let merge = github.merge_on_close;
    let pull = github
        .pulls
        .entry(number)
        .or_insert_with(|| pull_json(number, BRANCH));
    if merge {
        pull["state"] = json!("closed");
        pull["merged"] = json!(true);
        pull["merged_at"] = json!(Utc::now());
        pull["merge_commit_sha"] = json!(GROUP);
    }
    if pull["merged"] == json!(true) {
        return Status::UNPROCESSABLE_ENTITY.into_response();
    }
    pull["state"] = json!("closed");
    let pull = pull.clone();
    github.closed.push(number);
    Json(pull).into_response()
}

async fn open_pulls(
    State(github): State<MockGitHub>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Json<Value> {
    token_auth(&headers);
    let github = github.lock().unwrap();
    let mut open: Vec<_> = github
        .pulls
        .values()
        .filter(|pull| pull["state"] == "open")
        .filter(|pull| {
            let (_, branch) = query
                .get("head")
                .and_then(|head| head.split_once(':'))
                .unzip();
            branch.is_none_or(|branch| pull["head"]["ref"] == branch)
        })
        .cloned()
        .collect();
    open.sort_by_key(|pull| pull["number"].as_u64());
    Json(Value::Array(open))
}

async fn pull_reviews(
    State(github): State<MockGitHub>,
    Path(number): Path<u64>,
    headers: HeaderMap,
) -> Json<Value> {
    token_auth(&headers);
    Json(
        github
            .lock()
            .unwrap()
            .reviews
            .get(&number)
            .cloned()
            .unwrap_or_else(|| json!([])),
    )
}

/// The live tip of the default branch, which a conflict round compares with the base GitHub computed against.
async fn tip(
    State(github): State<MockGitHub>,
    Path(reference): Path<String>,
    headers: HeaderMap,
) -> Json<Value> {
    token_auth(&headers);
    // Every branch the fixture serves has the same tip: a retargeted pull request is refused by its name.
    assert!(
        matches!(reference.as_str(), "main" | "release"),
        "{reference}"
    );
    Json(json!({"sha": github.lock().unwrap().tip.unwrap_or(BASE)}))
}

async fn checks(
    State(github): State<MockGitHub>,
    Path(sha): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    token_auth(&headers);
    let pause = github.lock().unwrap().pause_checks.take();
    if let Some((started, resume)) = pause {
        started.notify_one();
        resume.notified().await;
    }
    let mut github = github.lock().unwrap();
    github.ci_reads += 1;
    if let Some(head) = github.push_after_checks.take() {
        github.pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(head);
    }
    if let Some(page) = &github.check_page {
        return Ok(Json(page.clone()));
    }
    let extra_commit = github.commits.contains_key(sha.as_str());
    if github.silent && !extra_commit && !matches!(sha.as_str(), BASE | GROUP) {
        return Ok(Json(json!({"total_count": 0, "check_runs": []})));
    }
    if sha == BASE && github.base_fails {
        return Err(StatusCode::BAD_GATEWAY);
    }
    actions::note_base(&mut github);
    let actions = match sha.as_str() {
        BASE | GROUP => github
            .commits
            .get(sha.as_str())
            .cloned()
            .unwrap_or_default(),
        sha if github.commits.contains_key(sha) => github.commits[sha].clone(),
        HEAD | MOVED | PENDING | WRONG_CHECK => github.actions.clone(),
        sha if github.known.contains_key(sha) => github.actions.clone(),
        _ => panic!("unexpected commit {sha}"),
    };
    let checked = if sha == WRONG_CHECK { HEAD } else { &sha };
    let mut runs = vec![
        json!({"name": "build", "head_sha": checked, "status": "completed", "conclusion": "success"}),
    ];
    runs.extend(actions.iter().map(|(name, status, conclusion)| {
        let mut run = json!({
            "name": name, "head_sha": checked, "status": status, "conclusion": conclusion,
            "app": {"id": 15368, "slug": "github-actions"}
        });
        if let Some(app) = github.check_apps.get(name) {
            run["app"] = app.clone();
        }
        let workflow = github.workflow_runs.get(name).copied().unwrap_or(7);
        let job = if sha == BASE || github.tip == Some(sha.as_str()) {
            actions::base_job(&github, &sha, name)
                .or_else(|| Some((workflow, job_id(&github, name)?)))
        } else if sha == GROUP || extra_commit {
            actions::group_job_for(&github, &sha, name)
                .map(|job| (actions::group_workflow_run(&github, &sha, name), job))
        } else {
            actions::head_job(&github, name).map(|job| (workflow, job))
        };
        if let Some((workflow, job)) = job {
            run["id"] = json!(job);
            run["details_url"] = json!(format!(
                "https://github.com/acme/probe-project/actions/runs/{workflow}/job/{job}"
            ));
        }
        run
    }));
    Ok(Json(json!({"total_count": runs.len(), "check_runs": runs})))
}

async fn statuses(
    State(github): State<MockGitHub>,
    Path(sha): Path<String>,
    headers: HeaderMap,
) -> Json<Value> {
    token_auth(&headers);
    let mut github = github.lock().unwrap();
    let known = github.known.get(sha.as_str()).copied();
    let extra_commit = github.commits.contains_key(sha.as_str());
    assert!(
        known.is_some()
            || extra_commit
            || matches!(
                sha.as_str(),
                HEAD | MOVED | PENDING | WRONG_CHECK | BASE | GROUP
            )
    );
    github.ci_reads += 1;
    if let Some(page) = &github.status_page {
        return Json(page.clone());
    }
    if github.silent && !extra_commit && !matches!(sha.as_str(), BASE | GROUP) {
        return Json(json!({"sha": sha, "total_count": 0, "statuses": []}));
    }
    let status = if let Some(known) = known {
        known
    } else if extra_commit || matches!(sha.as_str(), BASE | GROUP) {
        "success"
    } else if github.failing_ci {
        "failure"
    } else if sha == PENDING || (sha == MOVED && !github.moved_green) {
        "pending"
    } else {
        "success"
    };
    Json(json!({"sha": sha, "total_count": 1, "statuses": [
        {"context": "test", "state": status}
    ]}))
}

/// One directory of a pull request's exact live head. Any other commit or tree fails the test.
async fn git_tree(
    State(github): State<MockGitHub>,
    Path(sha): Path<String>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    headers: HeaderMap,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    token_auth(&headers);
    assert_eq!(query, None, "one directory at a time");
    let mut github = github.lock().unwrap();
    let directory = |name: &str, sha: &str| json!([{"path": name, "type": "tree", "sha": sha}]);
    let files = |github: &GitHub, head: &str| github.workflows.get(head).cloned();
    let entries = match sha.as_str() {
        GITHUB_TREE => directory("workflows", WORKFLOWS_TREE),
        WORKFLOWS_TREE => files(&github, &github.tree_head)
            .unwrap()
            .iter()
            .map(|file| json!({"path": file, "type": "blob", "sha": BASE}))
            .collect(),
        head => {
            assert!(
                github
                    .pulls
                    .values()
                    .any(|pull| pull["head"]["sha"] == head),
                "{head} is no pull request's head"
            );
            head.clone_into(&mut github.tree_head);
            let entries = files(&github, head)
                .map_or_else(|| json!([]), |_| directory(".github", GITHUB_TREE));
            let answer = github.root_tree.clone();
            if let Some(change) = github.after_tree.take() {
                change(&mut github);
            }
            if let Some((status, body)) = answer {
                return (status, Json(body)).into_response();
            }
            entries
        }
    };
    Json(json!({"sha": sha, "tree": entries, "truncated": false})).into_response()
}

/// The job the fixture's run named `name` reports, when it has a log.
fn job_id(github: &GitHub, name: &str) -> Option<u64> {
    let index = github.logs.keys().position(|logged| *logged == name)?;
    Some(JOB + u64::try_from(index).unwrap())
}

async fn merge_pull(
    State(github): State<MockGitHub>,
    Path(number): Path<u64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    token_auth(&headers);
    let mut github = github.lock().unwrap();
    let sha = body["sha"].as_str().unwrap();
    github.merges.push((number, sha.to_owned()));
    assert!(github.no_merge_queue);
    assert_eq!(body["merge_method"], "squash");
    if github.break_merge_response {
        let broken = futures::stream::iter([Err::<String, _>(std::io::Error::from(
            std::io::ErrorKind::BrokenPipe,
        ))]);
        return axum::body::Body::from_stream(broken).into_response();
    }
    if github.merge_status == StatusCode::OK {
        let pull = github.pulls.get_mut(&number).unwrap();
        assert_eq!(pull["head"]["sha"], sha);
        assert_eq!(pull["mergeable"], true);
        pull["merged"] = json!(true);
        pull["state"] = json!("closed");
    }
    if github.merge_status == StatusCode::TOO_MANY_REQUESTS {
        return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "1")]).into_response();
    }
    github.merge_status.into_response()
}

/// The live rules of Orbit's `main`.
fn orbit_ruleset() -> Value {
    json!([
        {"type": "merge_queue", "parameters": {"merge_method": "MERGE", "grouping_strategy": "ALLGREEN"}},
        {"type": "required_status_checks", "parameters": {
            "required_status_checks": [{"context": "Required checks", "integration_id": 15368}]
        }}
    ])
}

async fn branch_rules(
    State(github): State<MockGitHub>,
    headers: HeaderMap,
    live: Value,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    token_auth(&headers);
    match github.lock().unwrap().rules.clone() {
        Some(answer) => answer.into_response(),
        None => Json(live).into_response(),
    }
}

/// A pull request and the queue of one branch, as Orbit's admission guard reads them together.
async fn queue_target(github: &MockGitHub, variables: &Value) -> Json<Value> {
    let answer = || {
        let github = github.lock().unwrap();
        if let Some(reply) = &github.queue_reply {
            return reply.clone();
        }
        assert_eq!(
            [
                &variables["owner"],
                &variables["name"],
                &variables["branch"]
            ],
            ["hardimpactdev", "orbit", "main"]
        );
        let number = pr_number(&variables["id"]);
        let pull = &github.pulls[&number];
        let queue = (!github.no_merge_queue).then(|| json!({"id": "MQ_1"}));
        let pull_queue = queue.clone().filter(|_| pull["base"]["ref"] == "main");
        let entry = github
            .queued
            .contains(&number)
            .then(|| json!({"id": format!("MQE_{number}")}));
        let mut data = json!({
            "repository": {
                "nameWithOwner": "hardimpactdev/orbit",
                "defaultBranchRef": {"name": "main", "target": {"oid": github.tip.unwrap_or(BASE)}},
                "mergeQueue": queue
            },
            "node": {
                "state": pull["state"].as_str().unwrap().to_uppercase(), "isDraft": pull["draft"],
                "headRefOid": pull["head"]["sha"], "baseRefName": pull["base"]["ref"],
                "baseRepository": {"nameWithOwner": pull["base"]["repo"]["full_name"]},
                "mergeQueue": pull_queue, "mergeQueueEntry": entry,
                "timelineItems": {"nodes": github.timeline.get(&number).cloned().unwrap_or_default()}
            }
        });
        for (pointer, value) in &github.target_patch {
            *data.pointer_mut(pointer).unwrap() = value.clone();
        }
        json!({"data": data})
    };
    let pause = {
        let mut github = github.lock().unwrap();
        github.target_reads += 1;
        let read = github.target_reads;
        github.pause_target.take_if(|pause| pause.0 == read)
    };
    let Some((_, moment, started, resume)) = pause else {
        return Json(answer());
    };
    let before = answer();
    started.notify_one();
    resume.notified().await;
    Json(if moment == Moment::AnsweredBefore {
        before
    } else {
        answer()
    })
}

async fn graphql(
    State(github): State<MockGitHub>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    token_auth(&headers);
    let query = body["query"].as_str().unwrap();
    if query.contains("query QueueTarget") {
        return queue_target(&github, &body["variables"]).await;
    }
    let mut github = github.lock().unwrap();
    if query.contains("query DraftOrigin") {
        let number = pr_number(&body["variables"]["id"]);
        let is_draft = github
            .pulls
            .get(&number)
            .and_then(|pr| pr["draft"].as_bool())
            .unwrap_or(false);
        let nodes = if let Some(events) = github.draft_events.get(&number) {
            events.last().cloned().into_iter().collect::<Vec<_>>()
        } else if is_draft && !github.opened_as_draft.contains(&number) {
            // Existing fixtures create ready PRs via `pull_json` and mutate `pull["draft"] = true`
            // directly to simulate a human redraft.
            vec![json!({"__typename": "ConvertToDraftEvent", "actor": {"__typename": "User"}})]
        } else {
            Vec::new()
        };
        return Json(json!({"data": {"node": {
            "isDraft": is_draft,
            "timelineItems": {"nodes": nodes}
        }}}));
    }
    let draft = query.contains("convertPullRequestToDraft");
    if draft || query.contains("markPullRequestReadyForReview") {
        let number = pr_number(&body["variables"]["id"]);
        github.ready_calls += usize::from(!draft);
        let (head, is_draft) = {
            let pull = github.pulls.get_mut(&number).unwrap();
            assert_ne!(pull["draft"], draft);
            pull["draft"] = json!(draft);
            (pull["head"]["sha"].clone(), draft)
        };
        let event = if is_draft {
            json!({"__typename": "ConvertToDraftEvent", "actor": {"__typename": "Bot", "databaseId": 18}})
        } else {
            json!({"__typename": "ReadyForReviewEvent"})
        };
        github.draft_events.entry(number).or_default().push(event);
        return Json(
            json!({"data":{"change":{"pullRequest":{"headRefOid":head,"isDraft":is_draft}}}}),
        );
    }
    if query.contains("query QueueEntry") {
        if let Some(reply) = &github.queue_reply {
            return Json(reply.clone());
        }
        let number = pr_number(&body["variables"]["id"]);
        let head = github
            .pulls
            .get(&number)
            .map_or(HEAD, |pr| pr["head"]["sha"].as_str().unwrap());
        let entry = github
            .queued
            .contains(&number)
            .then(|| json!({"id": format!("MQ_{number}")}));
        let queue = (!github.no_merge_queue).then(|| json!({"id": "MQ_1"}));
        return Json(json!({"data":{"node":{
            "headRefOid": head, "mergeQueue": queue, "mergeQueueEntry": entry
        }}}));
    }
    if query.contains("dequeuePullRequest") {
        if github.dequeue_fails {
            return Json(json!({"errors":[{"message":"dequeue refused"}]}));
        }
        let number = pr_number(&body["variables"]["id"]);
        let before = github.queued.len();
        github.queued.retain(|&pr| pr != number);
        assert_eq!(github.queued.len(), before - 1);
        return Json(
            json!({"data":{"dequeuePullRequest":{"mergeQueueEntry":{"id": format!("MQ_{number}")}}}}),
        );
    }
    assert!(query.contains("enqueuePullRequest"));
    let input = &body["variables"]["input"];
    let number = pr_number(&input["pullRequestId"]);
    github.enqueues.push(number);
    if github.enqueue_lost {
        return Json(json!({"data": null}));
    }
    if let Some(error) = &github.enqueue_error {
        return Json(json!({"errors": [error]}));
    }
    if github.no_merge_queue {
        return Json(json!({"errors":[{"message":"Merge queue is not enabled for this branch"}]}));
    }
    match number {
        42 => assert_eq!(input["expectedHeadOid"], HEAD),
        49 => return Json(json!({"errors":[{"message":"head changed before enqueue"}]})),
        61..=63 | 70..=79 => {
            let pull = &github.pulls[&number];
            assert_ne!(pull["mergeable"], false);
            assert_eq!(input["expectedHeadOid"], pull["head"]["sha"]);
            assert!(!github.queued.contains(&number));
            github.queued.push(number);
            github.queue_event(number, json!({"__typename": "AddedToMergeQueueEvent"}));
        }
        _ => panic!("an ineligible PR reached the queue: {number}"),
    }
    if github.enqueue_unclear {
        return Json(json!({"data": {"enqueuePullRequest": null}}));
    }
    Json(json!({"data":{"enqueuePullRequest":{"mergeQueueEntry":{"id": format!("MQ_{number}")}}}}))
}

fn pr_number(id: &Value) -> u64 {
    id.as_str()
        .unwrap()
        .strip_prefix("PR_")
        .unwrap()
        .parse()
        .unwrap()
}

async fn task(project: i64, branch: &str, node: &str) -> (i64, i64) {
    let now = Utc::now();
    let instance = instances::insert(
        &instances::NewInstance {
            project_id: project,
            node: node.into(),
            worker_node: None,
            name: branch.into(),
            branch: Some(branch.into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: Map::new(),
        },
        now,
    )
    .await
    .unwrap();
    instances::restrict_guest(instance.id, instances::RestrictedGuestOwner::Task)
        .await
        .unwrap();
    instances::set_status(instance.id, "active", now)
        .await
        .unwrap();
    let task: i64 = db::sql(
        r#"INSERT INTO tasks (project_id, number, title, brief, status, created_at, updated_at, objectives)
           VALUES (?1,?3,'test','test','waiting_for_review',?2,?2,'[{"id":"tests","position":1,"title":"Verify","verify_note":"Inspect the result"}]') RETURNING id"#,
    )
    .unwrap()
    .bind(project)
    .bind(db::ts(now))
    .bind(crate::api::tests::next_task_number(project).await)
    .scalar()
    .await
    .unwrap()
    .unwrap();
    db::sql("INSERT INTO task_instances (task_id, name, instance_id) VALUES (?1, ?2, ?3)")
        .unwrap()
        .bind(task)
        .bind(branch)
        .bind(instance.id)
        .statement()
        .await
        .unwrap();
    db::sql(
        "INSERT INTO task_agents (id, task_id, scope_id, role, scope, provider, model, effort, state, created_at)
         VALUES (?1, ?1, ?1, 'reviewer', 'per_task_group', 'codex', 'test', 'high', 'idle', ?2)",
    )
    .unwrap()
    .bind(task)
    .bind(db::ts(now))
    .statement()
    .await
    .unwrap();
    for head in [HEAD, PENDING, WRONG_CHECK] {
        approve(task, head).await;
    }
    (task, instance.id)
}

/// Records the task reviewer's approval of `head`.
async fn approve(task: i64, head: &str) {
    db::sql(
        "INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
         VALUES (?1, ?1, ?1, ?2, 'review', ?2, ?3, ?4)",
    )
    .unwrap()
    .bind(task)
    .bind(head)
    .bind(json!({
        "objective_evidence":[{"id":"tests","evidence":"Checked changes"}],"verdict": "approved", "commit": head, "blocking_findings": [],
        "title": "Ready", "body": "Reviewed"
    }).to_string())
    .bind(db::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
}

async fn run(app: &Application, queue: &dyn TaskMergeQueue, task: i64, pr: u64) -> db::Operation {
    let operation = queue.start(task, pr).await.unwrap();
    assert_eq!(operation.kind, "tasks.pr_merge");
    app.resolve::<dyn Host>()
        .await
        .wait_operation(operation.id, Duration::from_secs(5))
        .await
        .unwrap();
    db::get_operation(operation.id).await.unwrap().unwrap()
}

#[laravel::test(app = app)]
async fn tasks_pr_merge_checks_task_authorship_review_and_ci_before_enqueuing(app: Application) {
    let s = state(&app).await;
    let queue = app.resolve::<dyn TaskMergeQueue>().await;
    let project = create_project(&s).await;
    record_serving().await;
    let (task, _) = task(project, BRANCH, SERVING_NODE).await;
    store_app(TEST_KEY).await;
    assert_eq!(
        queue.start(task, 42).await.unwrap_err().code,
        "extension.disabled"
    );
    enable_tasks(&s).await;
    assert_eq!(
        queue.start(task, 0).await.unwrap_err().code,
        "tasks.pr_merge.outside_task"
    );
    let op = run(&app, &*queue, task, 42).await;
    assert_eq!(
        op.error_code.as_deref(),
        Some("tasks.pr_merge.auto_merge_off")
    );
    assert_eq!(
        patch_project(&s, json!({"auto_merge": "on"})).await.0,
        StatusCode::OK
    );

    for (pr, code) in [
        (43, "review_required"),
        (44, "outside_author"),
        (45, "outside_task"),
        (46, "outside_task"),
        (47, "ci_not_green"),
        (48, "github"),
        (49, "github"),
        (50, "outside_author"),
    ] {
        let op = run(&app, &*queue, task, pr).await;
        assert_eq!(op.status, db::Status::Failed, "{pr}");
        assert_eq!(
            op.error_code.unwrap(),
            format!("tasks.pr_merge.{code}"),
            "{pr}"
        );
    }
    let op = run(&app, &*queue, task, 42).await;
    assert_eq!(op.status, db::Status::Succeeded);
    assert_operations_hold_none_of(&[TOKEN, "Reviewed"]).await;

    for path in [
        "/api/v1/tasks/1/pr-merge",
        "/api/v1/tasks/1/dependency-merge",
        "/api/v1/projects/probe-project/pr-merge",
    ] {
        assert_eq!(
            call(&s, Method::POST, path, None).await.0,
            StatusCode::NOT_FOUND
        );
    }
    let tools = tool_names(&s).await;
    assert!(
        !tools
            .iter()
            .any(|name| name.contains("pr-merge") || name.contains("dependency-merge"))
    );
}

fn node_order(kind: &str, params: &Value) -> Result<Value, ActionError> {
    match kind {
        action::INSTANCE_TASK_MERGE_BASE => {
            assert_eq!(params["commit"], HEAD);
            assert_eq!(params["base"], BASE);
            assert_eq!(params["base_branch"], "main");
            assert_eq!(params["source_token"], READ_TOKEN);
            Ok(Value::Null)
        }
        action::INSTANCE_CHECK => {
            assert_eq!(params["candidate_commit"], MOVED);
            assert_eq!(params["merge_round"]["head"], HEAD);
            assert_eq!(params["merge_round"]["base"], BASE);
            Ok(json!({"exit_code": 0, "output": ""}))
        }
        rpc::kind::TASK_RECEIPT => Ok(crate::api::tests::receipt_answer(params)),
        // `{}` is no `task.work` reply, so the fake answers the clean checkout the delivery left.
        rpc::kind::TASK_WORK => Ok(json!({})),
        rpc::kind::TASK_REVIEW_READY => Ok(json!(true)),
        rpc::kind::TASK_TURN => {
            let prompt = params["prompt"].as_str().unwrap();
            let role = if prompt.starts_with("Independently review") {
                assert!(prompt.contains(MOVED));
                "mcp:review:reviewer"
            } else if prompt.starts_with("Address the reviewer agent's blocking findings for ") {
                assert!(prompt.contains(MOVED), "{prompt}");
                assert!(
                    !prompt.contains(&format!("fetched main at {BASE}")),
                    "{prompt}"
                );
                "implementer"
            } else {
                assert!(prompt.contains(BASE), "{prompt}");
                "implementer"
            };
            assert!(!prompt.contains(READ_TOKEN));
            Ok(json!({"thread_id": role, "run_id": params["request_id"]}))
        }
        rpc::kind::TASK_HISTORY => Ok(crate::api::tests::history_answer(params)),
        rpc::kind::TASK_METRICS => Ok(json!({"usage":{"Err":""}, "line_diff":{"Err":""}})),
        action::INSTANCE_DESTROY => Ok(json!({"removed": true})),
        _ => panic!("unexpected order {kind}"),
    }
}

async fn group(s: &TestState, github: &MockGitHub, secret: Option<&str>) -> [(i64, i64); 3] {
    let project = create_project(s).await;
    enable_tasks(s).await;
    assert_eq!(
        patch_project(s, json!({"auto_merge": "on", "default_branch": "main"}))
            .await
            .0,
        StatusCode::OK
    );
    store_app_with_secret(TEST_KEY, secret).await;
    db::insert_node(BUILD_NODE, "10.44.0.42", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    let mut group = Vec::new();
    for number in 61..=63 {
        let branch = format!("{BRANCH}-{number}");
        let (task, instance) = task(project, &branch, BUILD_NODE).await;
        publication(task, number, HEAD).await;
        github
            .lock()
            .unwrap()
            .pulls
            .insert(number, pull_json(number, &branch));
        group.push((task, instance));
    }
    group.try_into().unwrap()
}

async fn publication(task: i64, number: u64, head: &str) {
    db::sql("INSERT INTO task_publications (task_id, pull_request) VALUES (?1, ?2)
             ON CONFLICT (task_id) DO UPDATE SET pull_request = excluded.pull_request")
        .unwrap()
        .bind(task)
        .bind(json!({"number": number, "url": format!("https://github.com/acme/probe-project/pull/{number}"), "commit": head}).to_string())
        .statement()
        .await
        .unwrap();
}

async fn settled(app: &Application, id: uuid::Uuid, task: i64) -> db::Operation {
    let host = app.resolve::<dyn Host>().await;
    host.wait_operation(id, Duration::from_secs(5))
        .await
        .unwrap();
    crate::api::tests::task_settled(app, task).await;
    db::get_operation(id).await.unwrap().unwrap()
}

/// Records `tasks` as their Project's dependency group in merge order, as Tasks keeps it.
async fn register(app: &Application, tasks: &[i64]) -> HostResult<()> {
    let project = db::sql("SELECT project_id FROM tasks WHERE id = ?1")
        .unwrap()
        .bind(tasks[0])
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap();
    app.resolve::<dyn TaskMergePolicy>()
        .await
        .register_dependency_group(project, tasks.to_vec())
        .await
}

/// Reconciles the pull request task `task` published, as a GitHub delivery for it does: the dependency group's
/// admission Operation this started, settled, or `None` when it started none (a refusal is recorded on the task).
async fn advance(app: &Application, task: i64) -> Option<db::Operation> {
    let before: Vec<_> = webhook::operations("tasks.dependency_merge")
        .await
        .into_iter()
        .map(|op| op.id)
        .collect();
    let queue = app.resolve::<dyn TaskMergeQueue>().await;
    queue.task_published(task).await.unwrap();
    let started: Vec<_> = webhook::operations("tasks.dependency_merge")
        .await
        .into_iter()
        .filter(|op| !before.contains(&op.id))
        .collect();
    assert!(started.len() <= 1, "{started:?}");
    match started.first() {
        Some(op) => Some(settled(app, op.id, task).await),
        None => None,
    }
}

fn close(github: &MockGitHub, number: u64, merged: bool) {
    let mut github = github.lock().unwrap();
    let pull = github.pulls.get_mut(&number).unwrap();
    pull["state"] = json!("closed");
    pull["merged"] = json!(merged);
}

#[tokio::test]
async fn tasks_dependency_group_admits_in_order_only_after_confirmed_merges() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let tasks = group(&s, &github, None).await.map(|(task, _)| task);
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        let host = app.resolve::<dyn Host>().await;
        db::sql("DELETE FROM task_publications WHERE task_id = ?1")
            .unwrap()
            .bind(tasks[2])
            .statement()
            .await
            .unwrap();
        register(&app, &tasks).await.unwrap();

        // Admission holds every task of the group: while another step holds one, it waits and admits nothing.
        let lock = host.try_lock("tasks", &tasks[1].to_string()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(300), queue.task_published(tasks[0]))
                .await
                .is_err()
        );
        assert!(
            webhook::operations("tasks.dependency_merge")
                .await
                .is_empty()
        );
        assert!(github.lock().unwrap().queued.is_empty());
        drop(lock);

        let op = advance(&app, tasks[0]).await.unwrap();
        assert_eq!(op.status, db::Status::Succeeded);
        // A queued pull request is not admitted again.
        assert!(advance(&app, tasks[0]).await.is_none());
        assert_eq!(github.lock().unwrap().queued, [61]);

        // A group member is never admitted on its own, nor before the task ahead of it merged.
        let op = settled(&app, queue.start(tasks[1], 62).await.unwrap().id, tasks[1]).await;
        assert_eq!(
            op.error_code.as_deref(),
            Some("tasks.pr_merge.dependency_group")
        );
        assert!(advance(&app, tasks[1]).await.is_none());
        assert_eq!(
            webhook::admission_refusal(&s, tasks[1]).await,
            "tasks.pr_merge.dependency_waiting"
        );
        // A group that overlaps the declared one is refused.
        assert_eq!(
            register(&app, &tasks[1..]).await.unwrap_err().code,
            "tasks.dependency_merge.invalid_group"
        );
        assert_eq!(github.lock().unwrap().queued, [61]);

        close(&github, 61, true);
        let op = advance(&app, tasks[1]).await.unwrap();
        assert_eq!(op.status, db::Status::Succeeded);
        assert_eq!(github.lock().unwrap().queued, [61, 62]);

        // The next task has not published its pull request: nothing is admitted.
        close(&github, 62, true);
        assert!(advance(&app, tasks[2]).await.is_none());
        assert_eq!(github.lock().unwrap().queued, [61, 62]);

        publication(tasks[2], 63, HEAD).await;
        let op = advance(&app, tasks[2]).await.unwrap();
        assert_eq!(op.status, db::Status::Succeeded);
        assert_eq!(github.lock().unwrap().queued, [61, 62, 63]);
    })
    .await;
}

#[tokio::test]
async fn tasks_dependency_group_blocks_after_upstream_closes_unmerged() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let tasks = group(&s, &github, None).await.map(|(task, _)| task);
        register(&app, &tasks).await.unwrap();
        let op = advance(&app, tasks[0]).await.unwrap();
        assert_eq!(op.status, db::Status::Succeeded);
        close(&github, 61, false);

        // The task ahead closed without merging: the next one waits and is never admitted.
        assert!(advance(&app, tasks[1]).await.is_none());
        assert_eq!(
            webhook::admission_refusal(&s, tasks[1]).await,
            "tasks.pr_merge.dependency_waiting"
        );
        assert_eq!(github.lock().unwrap().queued, [61]);
    })
    .await;
}

async fn observe(s: &TestState, instance: i64, thread: &str, receipt: Value) {
    let turn = s
        .bus
        .agent()
        .unwrap()
        .runs()
        .into_iter()
        .rfind(|run| run.kind == rpc::kind::TASK_TURN)
        .unwrap();
    let run = turn.params["request_id"].as_str().unwrap();
    let envelope = Observation {
        instance_id: u64::try_from(instance).unwrap(),
        thread_id: thread.into(),
        event_id: format!("finished-{run}"),
        project_id: "fixture".into(),
        delegated: false,
        initial: false,
        occurred_at: Utc::now(),
        event: Event::TurnFinished { run_id: run.into() },
    };
    crate::api::tests::finish_run(
        BUILD_NODE,
        &envelope,
        run,
        ReceiptFile::Present(receipt.to_string()),
    )
    .await;
}

#[tokio::test]
async fn tasks_conflict_round_requires_new_check_receipt_and_green_ci() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), webhook::conflict_node_order, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = webhook::conflict_task(&s, &github, None).await;
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        let node = s.bus.agent().unwrap();
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = json!(false);

        // The merge queue never admits a conflicted pull request, and never starts a round itself.
        let refused = run(&app, &*queue, task, 61).await;
        assert_eq!(refused.error_code.as_deref(), Some("tasks.pr_merge.conflict"));
        assert!(node.runs().is_empty());

        let path = format!("/api/v1/tasks/{task}/resolve-conflicts");
        let (status, body) = call(&s, Method::POST, &path, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let round = body["data"]["id"].as_str().unwrap().parse().unwrap();
        assert_eq!(settled(&app, round, task).await.status, db::Status::Succeeded);
        crate::extensions::settle_background().await;
        assert_eq!(
            node.runs().iter().map(|run| run.kind.as_str()).collect::<Vec<_>>(),
            [action::INSTANCE_TASK_MERGE_BASE, rpc::kind::TASK_TURN]
        );
        // The round revoked the published head's approval for merging.
        assert_eq!(run(&app, &*queue, task, 61).await.error_code.as_deref(), Some("tasks.pr_merge.review_required"));

        // Exercise the new remote head before its review receipt arrives.
        {
            let mut github = github.lock().unwrap();
            let pull = github.pulls.get_mut(&61).unwrap();
            pull["head"]["sha"] = json!(MOVED);
            pull["mergeable"] = json!(true);
        }
        assert_eq!(run(&app, &*queue, task, 61).await.error_code.as_deref(), Some("tasks.pr_merge.review_required"));
        node.hold_kind(action::INSTANCE_SLEEP_FROZEN);
        observe(&s, instance, "implementer", json!({
            "candidate_commit": MOVED, "check_results": [], "objective_evidence":[{"id":"tests","evidence":"Checked changes"}],"verification_summary": "Merged the default branch"
        })).await;
        let check = db::sql("SELECT id FROM operations WHERE kind = 'tasks.check'")
            .unwrap().scalar::<String>().await.unwrap().unwrap();
        assert_eq!(settled(&app, check.parse().unwrap(), task).await.status, db::Status::Succeeded);
        // The push did not reach the bundle store in this fixture, so wait for the background
        // publication failure and park refusal to settle before probing the merge queue.
        webhook::flagged_publication(&app, &s, task).await;
        webhook::park_refused(&app, task, instance).await;
        crate::extensions::settle_background().await;
        assert_eq!(run(&app, &*queue, task, 61).await.error_code.as_deref(), Some("tasks.pr_merge.review_required"));
        assert!(github.lock().unwrap().queued.is_empty());

        // The head already landed on the remote: record it without pushing.
        let (status, body) = call(&s, Method::POST, &path, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let id = body["data"]["id"].as_str().unwrap().parse().unwrap();
        assert_eq!(settled(&app, id, task).await.result.unwrap()["outcome"], "already_published");
        crate::extensions::settle_background().await;

        observe(&s, instance, "mcp:review:reviewer", json!({
            "commit": MOVED, "objective_evidence":[{"id":"tests","evidence":"Checked changes"}],"verdict": "approved", "blocking_findings": [],
            "title": "Ready after conflict resolution", "body": "Reviewed"
        })).await;
        // Recovery and review each schedule a CI read. Finish both while the head is still pending
        // so only the explicit green delivery below can mark it ready and start admission.
        crate::extensions::settle_background().await;
        // With auto_merge on, the repaired head still needs ordinary admission: green CI on the new head.
        assert_eq!(run(&app, &*queue, task, 61).await.error_code.as_deref(), Some("tasks.pr_merge.not_ready"));
        let before = webhook::operations("tasks.pr_merge").await;
        github.lock().unwrap().moved_green = true;
        queue.task_published(task).await.unwrap();
        let admission = webhook::operations("tasks.pr_merge").await.into_iter()
            .find(|op| !before.iter().any(|old| old.id == op.id))
            .expect("green CI starts admission for the reviewed head");
        assert_eq!(settled(&app, admission.id, task).await.status, db::Status::Succeeded);
        assert_eq!(github.lock().unwrap().ready_calls,1);
        assert_eq!(github.lock().unwrap().queued, [61]);
        assert_operations_hold_none_of(&[TOKEN, READ_TOKEN]).await;
    }).await;
}

enum DraftReview {
    Pending,
    Received,
}

async fn managed_draft(task: i64, head: &str, review: DraftReview) {
    let reviewed = matches!(review, DraftReview::Received);
    db::sql("UPDATE task_workflows SET state=json_set(json_remove(state,'$.review.delivery'),'$.review.draft',json(?2)) WHERE task_id=?1")
        .unwrap().bind(task).bind(json!({"head":head,"needs_evidence":false,"reviewed":reviewed,"ci":null}).to_string())
        .statement().await.unwrap();
}
