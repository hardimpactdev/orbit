//! GitHub Actions as the fixture serves it for the published head: its run attempt, jobs, logs, planner scope and
//! changed files, the recent runs of other work, and the rerun endpoints.
//!
//! Unless a test says otherwise, each red job fails in `src/lib.rs` of package `probe`, which the pull request changes,
//! so its failure is the task's. A check that is red on the base branch failed the same way in a run of its own.

use axum::response::{IntoResponse as _, Response};

use super::*;

/// The merge commit the head's checks ran on, and its tree.
pub(super) const MERGE: &str = "9999999999999999999999999999999999999999";
const TREE: &str = "8888888888888888888888888888888888888888";
/// The head of another pull request.
pub(super) const PEER_HEAD: &str = "7777777777777777777777777777777777777777";
const PEER_MERGE: &str = "6666666666666666666666666666666666666666";
/// Job IDs of the head's jobs without a log of their own, and how far an attempt moves them.
const UNLOGGED: u64 = 100;
const PER_ATTEMPT: u64 = 1000;
/// The run of the first peer. Its one job is ten times its ID.
const PEER: u64 = 100;
const WORKFLOW: &str = ".github/workflows/ci.yml";

/// A run of other work with one failed job.
#[derive(Clone)]
pub(super) struct Peer {
    pub event: &'static str,
    pub pull_request: Option<u64>,
    pub branch: &'static str,
    pub job: &'static str,
    pub log: String,
    pub hours_ago: i64,
    pub scope: Option<Value>,
    pub path: &'static str,
    /// The commit it ran on.
    pub head: &'static str,
    /// The log of the first of its two attempts, when it ran twice.
    pub earlier: Option<String>,
}

impl Peer {
    /// A push to `main` that failed in `job` with `log`.
    pub(super) fn main(job: &'static str, log: &str) -> Self {
        Self {
            event: "push",
            pull_request: None,
            branch: "main",
            job,
            log: log.into(),
            hours_ago: 2,
            scope: None,
            path: "docs/a.md",
            head: PEER_HEAD,
            earlier: None,
        }
    }

    /// Pull request 300, which changes only prose, failed in `job` with `log`.
    pub(super) fn pull(job: &'static str, log: &str) -> Self {
        Self {
            event: "pull_request",
            pull_request: Some(300),
            branch: "other-work",
            scope: Some(scope(&["docs/a.md"], &[], &[])),
            ..Self::main(job, log)
        }
    }
}

/// What the fixture's GitHub Actions remembers.
#[derive(Default)]
pub(super) struct Actions {
    /// Reruns GitHub accepted: the head's attempt is one more.
    pub reruns: u32,
    /// GitHub still shows the failed attempt after it accepted a rerun, as it does for a moment.
    pub lags: bool,
    /// Every rerun request, answered or not.
    pub requested: Vec<String>,
    /// GitHub answers a rerun with this status instead of accepting it.
    pub rerun_status: Option<u16>,
    /// The installation did not approve Actions write access.
    pub read_only: bool,
    /// The planner's scope; `Some(Null)` for a run that published none.
    pub scope: Option<Value>,
    /// The changed files of pull request 61 to 63, `src/lib.rs` unless set.
    pub files: Option<Vec<Value>>,
    /// The whole log of a job, without the failure the fixture adds to every other one.
    pub raw_logs: HashMap<&'static str, String>,
    /// The steps of every head job, when a test sets them.
    pub steps: Option<Value>,
    pub peers: Vec<Peer>,
    /// The red checks of the base branch by commit, whose runs stay listed once it recovers.
    pub base: Vec<(&'static str, &'static str)>,
    /// The log of the base branch's red jobs, unless they fail as the head's own do.
    pub base_log: Option<String>,
    /// The log of the attempt before the one the base branch shows.
    pub base_earlier: Option<String>,
    /// GitHub fails each read of another pull request's files while set.
    pub peer_files_fail: bool,
    /// GitHub fails each read of the head's jobs while set.
    pub unreadable: bool,
    /// Jobs of the workflow that the required summary does not need.
    pub optional: Vec<&'static str>,
}

/// What nextest prints when `test` fails in `package`.
pub(super) fn failed(package: &str, test: &str) -> String {
    failed_all(&[(package, test)])
}

/// What Conn for Mac's parallel runner prints when `test` in `file` fails in the library of `package`.
pub(super) fn failed_gpui(package: &str, test: &str, file: &str) -> String {
    let label = format!("{package} (lib)");
    let result = "test result: FAILED. 39 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.20s";
    let panic = format!("thread '{test}' (81) panicked at {file}:201:5:\nnot reconnected\n");
    format!(
        "  [FAILED (exit 101)   1.2s] {label} — {result}\n--- output: {label} ---\n\nrunning 40 tests\ntest {test} ... FAILED\n\n\
         failures:\n\n---- {test} stdout ----\n\n{panic}\n\nfailures:\n    {test}\n\n{result}\n\n--- end: {label} ---\n\n\
         ==> failure recap (full output above)\nFAILED {label} (exit 101)\n  {}\n==> 1 test target(s) failed in 12.3s\n\
         ##[error]Process completed with exit code 1.\n",
        panic.trim_end().replace('\n', "\n  ")
    )
}

/// The log of a run that counts one more failure than it names.
pub(super) fn failed_short(package: &str, test: &str) -> String {
    failed_all(&[(package, test)]).replace(" 1 failed", " 2 failed")
}

/// [`failed`] with so much output that the excerpt keeps the summary and what nextest lists after it, but not the
/// failure's first line.
pub(super) fn failed_verbose(package: &str, test: &str) -> String {
    let output = "    the fixture answered a request\n".repeat(600);
    let first = format!("FAIL [   0.010s] {package} {test}\n");
    let panic = format!("thread '{test}' (7) panicked at crates/other/src/lib.rs:7:5:\nboom\n");
    failed(package, test).replacen(&first, &format!("{first}{output}{panic}{output}"), 1)
}

/// Python's words for the unittest `test` failing.
pub(super) fn failed_unittest(test: &str) -> String {
    format!(
        "FAIL: test_a ({test})\nFAILED (failures=1)\n##[error]Process completed with exit code 1.\n"
    )
}

/// The log of a failed run of several tests: nextest names each as it fails and again after its summary.
pub(super) fn failed_all(tests: &[(&str, &str)]) -> String {
    let list: String = tests
        .iter()
        .map(|(package, test)| format!("FAIL [   0.010s] {package} {test}\n"))
        .collect();
    let failed = tests.len();
    format!(
        "{list}Summary [   1.000s] {} tests run: 7 passed, {failed} failed, 0 skipped\n{list}\
         ##[error]Process completed with exit code 100.\n",
        failed + 7
    )
}

/// The scope of a change to `paths` that `direct` packages own and `related` ones can feel.
pub(super) fn scope(paths: &[&str], direct: &[&str], related: &[&str]) -> Value {
    json!({
        "version": 1, "repository": "acme/probe-project", "workflow": WORKFLOW, "paths": paths, "complete": true,
        "aggregate": "Required checks", "suites": [], "direct": direct, "related": related,
        "known": ["conn-panel-device", "orbit-agent", "orbit-hub", "orbit-proto", "probe"],
    })
}

fn head(github: &GitHub) -> String {
    let live = github
        .pulls
        .get(&61)
        .map_or(HEAD, |pull| pull["head"]["sha"].as_str().unwrap());
    // Run 7 ran on a real commit of a test's Git repository only once the test says so.
    let ran = if github.known.contains_key(live) {
        MOVED
    } else {
        live
    };
    github.run_head.unwrap_or(ran).to_owned()
}

/// The job the fixture's red or logged run `name` reports on the head.
pub(super) fn head_job(github: &GitHub, name: &str) -> Option<u64> {
    let attempt = u64::from(attempt(github) - 1) * PER_ATTEMPT;
    if let Some(job) = job_id(github, name) {
        return Some(job + attempt);
    }
    let index = github
        .actions
        .iter()
        .position(|(run, _, conclusion)| *run == name && *conclusion == Some("failure"))?;
    let own_app = github
        .check_apps
        .get(name)
        .is_none_or(|app| app["id"] == 15368);
    own_app.then(|| JOB + UNLOGGED + attempt + u64::try_from(index).unwrap())
}

/// The job the fixture's merge-group run reports on [`GROUP`].
pub(super) fn group_job(github: &GitHub, name: &str) -> Option<u64> {
    group_job_for(github, GROUP, name)
}

pub(super) fn group_job_for(github: &GitHub, sha: &str, name: &str) -> Option<u64> {
    let attempt = u64::from(attempt(github) - 1) * PER_ATTEMPT;
    if let Some(job) = job_id(github, name) {
        return Some(job + attempt);
    }
    let index = github
        .commits
        .get(sha)?
        .iter()
        .position(|(run, _, conclusion)| *run == name && *conclusion == Some("failure"))?;
    let own_app = github
        .check_apps
        .get(name)
        .is_none_or(|app| app["id"] == 15368);
    own_app.then(|| JOB + UNLOGGED + attempt + u64::try_from(index).unwrap())
}

fn attempt(github: &GitHub) -> u32 {
    if github.ci.lags {
        1
    } else {
        github.ci.reruns + 1
    }
}

fn workflow_run(github: &GitHub, name: &str) -> u64 {
    github.workflow_runs.get(name).copied().unwrap_or(7)
}

fn extra_group_commits(github: &GitHub) -> Vec<&'static str> {
    let mut commits: Vec<_> = github
        .commits
        .keys()
        .copied()
        .filter(|&sha| sha != BASE && sha != GROUP && github.tip != Some(sha))
        .collect();
    commits.sort_unstable();
    commits
}

pub(super) fn group_workflow_run(github: &GitHub, sha: &str, name: &str) -> u64 {
    let base = workflow_run(github, name);
    if sha == GROUP {
        return base;
    }
    if let Some(index) = extra_group_commits(github)
        .iter()
        .position(|&candidate| candidate == sha)
    {
        return 50 + u64::try_from(index).unwrap() * 10 + (base % 10);
    }
    base
}

fn serving_group_sha(github: &GitHub, id: u64) -> Option<&'static str> {
    for sha in extra_group_commits(github) {
        if github.commits.get(sha).is_some_and(|runs| {
            runs.iter()
                .any(|(name, ..)| group_workflow_run(github, sha, name) == id)
        }) {
            return Some(sha);
        }
    }
    if github.tip != Some(GROUP)
        && !github.actions.iter().any(|run| run.2 == Some("failure"))
        && github.commits.get(GROUP).is_some_and(|runs| {
            runs.iter()
                .any(|(name, ..)| workflow_run(github, name) == id)
        })
    {
        return Some(GROUP);
    }
    None
}

fn group_run_json(github: &GitHub, sha: &str, id: u64) -> Value {
    let runs = github.commits.get(sha).map(Vec::as_slice).unwrap_or(&[]);
    let working = runs
        .iter()
        .any(|run| group_workflow_run(github, sha, run.0) == id && run.1 != "completed");
    let failed = runs.iter().any(|run| {
        group_workflow_run(github, sha, run.0) == id
            && !matches!(run.2, Some("success" | "skipped"))
    });
    let ended = if failed { "failure" } else { "success" };
    json!({
        "id": id, "run_attempt": attempt(github), "repository": {"id": 1}, "workflow_id": 2, "path": WORKFLOW,
        "head_sha": sha, "head_branch": "gh-readonly-queue/main/pr-61-0123", "event": "merge_group",
        "status": if working { "in_progress" } else { "completed" },
        "conclusion": (!working).then_some(ended), "pull_requests": [],
        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:01:00Z",
    })
}

fn run_json(github: &GitHub, id: u64) -> Value {
    let any = |red: &dyn Fn(&ActionsRun) -> bool| {
        github
            .actions
            .iter()
            .any(|run| workflow_run(github, run.0) == id && red(run))
    };
    let working = any(&|run| run.1 != "completed");
    let failed = any(&|run| !matches!(run.2, Some("success" | "skipped")));
    let ended = if failed { "failure" } else { "success" };
    json!({
        "id": id, "run_attempt": attempt(github), "repository": {"id": 1}, "workflow_id": 2, "path": WORKFLOW,
        "head_sha": head(github), "head_branch": format!("{BRANCH}-61"), "event": "pull_request",
        "status": if working { "in_progress" } else { "completed" },
        "conclusion": (!working).then_some(ended), "pull_requests": [{"number": 61}],
        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:01:00Z",
    })
}

fn peer_json(id: u64, peer: &Peer) -> Value {
    let at = Utc::now() - TimeDelta::hours(peer.hours_ago);
    json!({
        "id": id, "run_attempt": 1 + u32::from(peer.earlier.is_some()), "repository": {"id": 1},
        "workflow_id": 2, "path": WORKFLOW, "head_sha": peer.head, "head_branch": peer.branch, "event": peer.event, "status": "completed",
        "conclusion": "failure", "created_at": at, "updated_at": at,
        "pull_requests": peer.pull_request.map(|number| json!({"number": number})).into_iter().collect::<Vec<_>>(),
    })
}

fn job_json(
    run: u64,
    attempt: u32,
    id: u64,
    name: &str,
    sha: &str,
    status: &str,
    conclusion: Option<&str>,
) -> Value {
    json!({
        "id": id, "run_id": run, "run_attempt": attempt, "name": name, "head_sha": sha, "labels": ["ubuntu-24.04"],
        "status": status, "conclusion": conclusion, "created_at": "2026-01-01T00:00:00Z", "completed_at": Utc::now(),
    })
}

/// The log a red job has unless a test gives it another one.
fn own_failure(name: &str) -> String {
    let test = format!("tests::{}", name.replace(' ', "_"));
    format!(
        "thread '{test}' (1) panicked at src/lib.rs:7:5:\n{}",
        failed("probe", &test)
    )
}

fn peer(github: &GitHub, id: u64) -> Option<Peer> {
    let index = usize::try_from(id.checked_sub(PEER)?).ok()?;
    let base = github.ci.base.iter().map(|(sha, name)| {
        let own = match github.logs.get(name) {
            Some(Ok(log)) => format!("{log}\n{}", own_failure(name)),
            _ => own_failure(name),
        };
        Peer {
            head: sha,
            earlier: github.ci.base_earlier.clone(),
            ..Peer::main(name, github.ci.base_log.as_ref().unwrap_or(&own))
        }
    });
    github.ci.peers.iter().cloned().chain(base).nth(index)
}

/// Remembers the red checks of the base branch's tip, whose runs GitHub lists from now on.
pub(super) fn note_base(github: &mut GitHub) {
    let tip = github.tip.unwrap_or(BASE);
    let mut red: Vec<_> = github
        .commits
        .get(tip)
        .into_iter()
        .flatten()
        .filter(|run| run.2 == Some("failure"))
        .map(|run| (tip, run.0))
        .filter(|run| !github.ci.base.contains(run))
        .collect();
    red.sort_unstable();
    github.ci.base.extend(red);
}

/// The run and job that check `name` reports on the base branch's commit `sha`.
pub(super) fn base_job(github: &GitHub, sha: &str, name: &str) -> Option<(u64, u64)> {
    let index = github.ci.base.iter().position(|run| *run == (sha, name))?;
    let run = PEER + u64::try_from(github.ci.peers.len() + index).unwrap();
    Some((run, run * 10 + u64::from(github.ci.base_earlier.is_some())))
}

/// Runs 7 and 8 as the review evidence tests need them while no test set the head's own runs.
fn settled_run(github: &GitHub, id: u64) -> Value {
    let done = id == 7;
    json!({
        "id": id, "run_attempt": 1, "repository": {"id": 1}, "workflow_id": 2,
        "head_sha": github.run_head.unwrap_or(MOVED), "event": "pull_request", "status": if done { "completed" } else { "in_progress" },
        "conclusion": done.then_some("success"),
        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:01:00Z"
    })
}

fn settled_jobs(github: &GitHub, id: u64) -> Vec<Value> {
    let ran_on = github.run_head.unwrap_or(MOVED);
    let verify = job_json(id, 1, JOB, "verify", ran_on, "completed", Some("success"));
    let optional = job_json(id, 1, JOB + 1, "optional", MOVED, "in_progress", None);
    if id == 7 {
        vec![verify]
    } else {
        vec![verify, optional]
    }
}

async fn runs(State(github): State<MockGitHub>) -> Json<Value> {
    let mut github = github.lock().unwrap();
    note_base(&mut github);
    let mut runs: Vec<_> = (PEER..)
        .map_while(|id| Some(peer_json(id, &peer(&github, id)?)))
        .collect();
    // The head's own run is listed too and never counts.
    runs.push(run_json(&github, 7));
    Json(json!({"total_count": runs.len(), "workflow_runs": runs}))
}

async fn run(State(github): State<MockGitHub>, Path(id): Path<u64>) -> Json<Value> {
    let github = github.lock().unwrap();
    Json(if let Some(peer) = peer(&github, id) {
        peer_json(id, &peer)
    } else if let Some(sha) = serving_group_sha(&github, id) {
        group_run_json(&github, sha, id)
    } else if github.actions.is_empty() {
        settled_run(&github, id)
    } else {
        run_json(&github, id)
    })
}

/// An earlier attempt of another run.
async fn earlier(
    State(github): State<MockGitHub>,
    Path((id, read)): Path<(u64, u32)>,
) -> Json<Value> {
    let mut run = peer_json(id, &peer(&github.lock().unwrap(), id).unwrap());
    run["run_attempt"] = json!(read);
    Json(run)
}

async fn jobs(State(github): State<MockGitHub>, Path((id, read)): Path<(u64, u32)>) -> Response {
    let github = github.lock().unwrap();
    if github.ci.unreadable {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    let jobs: Vec<Value> = if let Some(peer) = peer(&github, id) {
        // A rerun gets a new job ID. Attempt one keeps the ID GitHub already reported.
        let mut job = job_json(
            id,
            read,
            id * 10 + u64::from(read - 1),
            peer.job,
            peer.head,
            "completed",
            Some("failure"),
        );
        job["completed_at"] = json!(Utc::now() - TimeDelta::hours(peer.hours_ago));
        vec![job]
    } else if let Some(sha) = serving_group_sha(&github, id) {
        if read != attempt(&github) {
            return StatusCode::NOT_FOUND.into_response();
        }
        github
            .commits
            .get(sha)
            .into_iter()
            .flatten()
            .filter(|(name, ..)| group_workflow_run(&github, sha, name) == id)
            .filter_map(|(name, status, conclusion)| {
                let mut job = job_json(
                    id,
                    read,
                    group_job_for(&github, sha, name)?,
                    name,
                    sha,
                    status,
                    *conclusion,
                );
                if let Some(steps) = &github.ci.steps {
                    job["steps"] = steps.clone();
                }
                Some(job)
            })
            .collect()
    } else if github.actions.is_empty() {
        settled_jobs(&github, id)
    } else if read != attempt(&github) {
        return StatusCode::NOT_FOUND.into_response();
    } else {
        let sha = head(&github);
        github
            .actions
            .iter()
            .filter(|(name, ..)| workflow_run(&github, name) == id)
            .filter_map(|(name, status, conclusion)| {
                let mut job = job_json(
                    id,
                    read,
                    head_job(&github, name)?,
                    name,
                    &sha,
                    status,
                    *conclusion,
                );
                if let Some(steps) = &github.ci.steps {
                    job["steps"] = steps.clone();
                }
                Some(job)
            })
            .collect()
    };
    Json(json!({"total_count": jobs.len(), "jobs": jobs})).into_response()
}

async fn artifacts(State(github): State<MockGitHub>, Path(id): Path<u64>) -> Json<Value> {
    let github = github.lock().unwrap();
    if serving_group_sha(&github, id).is_some() {
        return Json(json!({"total_count": 0, "artifacts": []}));
    }
    let (published, sha) = match peer(&github, id) {
        Some(peer) => (peer.scope.is_some(), PEER_HEAD.to_owned()),
        None => (github.ci.scope != Some(Value::Null), head(&github)),
    };
    let artifacts: Vec<_> = published
        .then(|| {
            json!({"id": id, "name": "ci-scope-v1-attempt-1", "size_in_bytes": 500, "expired": false,
                   "workflow_run": {"id": id, "head_sha": sha}})
        })
        .into_iter()
        .collect();
    Json(json!({"total_count": artifacts.len(), "artifacts": artifacts}))
}

async fn artifact(State(github): State<MockGitHub>, Path(id): Path<u64>) -> Vec<u8> {
    use std::io::Write as _;
    let github = github.lock().unwrap();
    let mut scope = match peer(&github, id) {
        Some(peer) => peer.scope.clone().unwrap(),
        None => github
            .ci
            .scope
            .clone()
            .unwrap_or_else(|| scope(&["src/lib.rs"], &["probe"], &["probe"])),
    };
    let contributors: Vec<_> = github
        .actions
        .iter()
        .map(|run| run.0)
        .filter(|name| !github.ci.optional.contains(name))
        .collect();
    scope["contributors"] = json!(contributors);
    let peer = peer(&github, id);
    scope["run"] = json!(id);
    scope["attempt"] = json!(1);
    scope["pull_request"] = json!(peer.as_ref().map_or(Some(61), |peer| peer.pull_request));
    scope["base"] = json!(BASE);
    scope["head"] = peer
        .as_ref()
        .map_or_else(|| json!(head(&github)), |_| json!(PEER_HEAD));
    scope["merge"] = json!(if peer.is_some() { PEER_MERGE } else { MERGE });
    scope["tree"] = json!(TREE);
    let mut archive = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    archive
        .start_file("scope.json", zip::write::SimpleFileOptions::default())
        .unwrap();
    archive.write_all(scope.to_string().as_bytes()).unwrap();
    archive.finish().unwrap().into_inner()
}

async fn log(
    State(github): State<MockGitHub>,
    Path(job): Path<u64>,
    headers: HeaderMap,
) -> Response {
    assert_eq!(headers[AUTHORIZATION], format!("Bearer {ACTIONS_TOKEN}"));
    let github = github.lock().unwrap();
    if let Some(peer) = peer(&github, job / 10) {
        let earlier = peer.earlier.filter(|_| job.is_multiple_of(10));
        return earlier.unwrap_or(peer.log).into_response();
    }
    let named = github
        .actions
        .iter()
        .find(|(name, ..)| head_job(&github, name) == Some(job))
        .or_else(|| {
            github
                .commits
                .get(GROUP)?
                .iter()
                .find(|(name, ..)| group_job(&github, name) == Some(job))
        })
        .or_else(|| {
            extra_group_commits(&github).into_iter().find_map(|sha| {
                github
                    .commits
                    .get(sha)?
                    .iter()
                    .find(|(name, ..)| group_job_for(&github, sha, name) == Some(job))
            })
        });
    if let Some(raw) = named.and_then(|(name, ..)| github.ci.raw_logs.get(name)) {
        return raw.clone().into_response();
    }
    let index = usize::try_from((job - JOB) % PER_ATTEMPT).unwrap();
    let mut log = match github.logs.values().nth(index).cloned() {
        Some(Ok(log)) => log,
        Some(Err(status)) => {
            let refused = Json(json!({"message": "unavailable"}));
            return (StatusCode::from_u16(status).unwrap(), refused).into_response();
        }
        None => String::new(),
    };
    if let Some((name, ..)) = named {
        log.push('\n');
        log.push_str(&own_failure(name));
    }
    log.into_response()
}

async fn rerun(
    State(github): State<MockGitHub>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    request: axum::extract::Request,
) -> Response {
    assert_eq!(
        request.headers()[AUTHORIZATION],
        format!("Bearer {RERUN_TOKEN}")
    );
    let mut github = github.lock().unwrap();
    github.ci.requested.push(uri.path().to_owned());
    if let Some(status) = github.ci.rerun_status {
        return (
            StatusCode::from_u16(status).unwrap(),
            Json(json!({"message": "refused"})),
        )
            .into_response();
    }
    github.ci.reruns += 1;
    StatusCode::CREATED.into_response()
}

/// `GET /pulls/{number}/files`.
pub(super) async fn files(State(github): State<MockGitHub>, Path(number): Path<u64>) -> Response {
    let github = github.lock().unwrap();
    if number == 300 && github.ci.peer_files_fail {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    Json(json!(changed(&github, number))).into_response()
}

pub(super) fn changed(github: &GitHub, number: u64) -> Vec<Value> {
    let peer = github
        .ci
        .peers
        .iter()
        .find(|peer| number != 61 && peer.pull_request == Some(number));
    match (peer, &github.ci.files) {
        (Some(peer), _) => vec![json!({"filename": peer.path})],
        (None, Some(files)) => files.clone(),
        (None, None) => vec![json!({"filename": "src/lib.rs"})],
    }
}

/// `GET /git/commits/{sha}` for the tested merges.
pub(super) async fn commit(State(github): State<MockGitHub>, Path(sha): Path<String>) -> Response {
    let head = match sha.as_str() {
        MERGE => head(&github.lock().unwrap()),
        PEER_MERGE => PEER_HEAD.to_owned(),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    Json(json!({"sha": sha, "tree": {"sha": TREE}, "parents": [{"sha": BASE}, {"sha": head}]}))
        .into_response()
}

pub(super) fn routes() -> Router<MockGitHub> {
    Router::new()
        .route("/runs", get(runs))
        .route("/runs/{id}", get(run))
        .route("/runs/{id}/attempts/{attempt}", get(earlier))
        .route("/runs/{id}/attempts/{attempt}/jobs", get(jobs))
        .route("/runs/{id}/artifacts", get(artifacts))
        .route("/runs/{id}/rerun-failed-jobs", post(rerun))
        .route("/artifacts/{id}/zip", get(artifact))
        .route("/jobs/{job}/logs", get(log))
        .route("/jobs/{job}/rerun", post(rerun))
}
