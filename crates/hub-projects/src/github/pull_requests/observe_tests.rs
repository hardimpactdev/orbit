//! The observer against a recorded private repository, on tokio's clock: time only passes while the loop waits.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use laravel::Application;
use laravel::http::client::{self, FakeResponse, Request};
use orbit_hub_test_support::github::{TEST_KEY, store_app_with_secret};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::{PERIOD, PrObserver};
use crate::db::{
    projects::{self, ProjectFields},
    pull_requests::{self as store, ListFilter, SourceState},
};
use crate::github::Repository;
use crate::github::pull_requests::{
    DetailCache, DiffParams, fetch_pr_activity, fetch_pr_detail, fetch_pr_diff,
};
use crate::github::read_cache::ReadCache;

const API: &str = "https://api.github.com";
const REPOSITORY: i64 = 901;
const MINUTE: Duration = Duration::from_secs(60);

/// One GraphQL read GitHub got.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Read {
    Open,
    Closed,
    Pull(i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenStep {
    Lookup,
    Mint,
}

/// `client/app`, a private repository with open pull requests #1 and #2.
struct GitHub {
    reads: Vec<(Instant, Read)>,
    /// The body of every token request.
    mints: Vec<Value>,
    /// What the installation lets a token hold.
    grants: Vec<&'static str>,
    head: &'static str,
    state: &'static str,
    runs: BTreeMap<&'static str, i64>,
    /// The next such read answers with a rate limit of five minutes.
    limit: Option<Read>,
    /// The next such step to a token answers with a rate limit of five minutes.
    limit_token: Option<TokenStep>,
    /// Every GraphQL read answers with this status and message.
    refuse: Option<(u16, &'static str)>,
}

type Shared = Arc<Mutex<GitHub>>;

fn lock(github: &Shared) -> MutexGuard<'_, GitHub> {
    github.lock().unwrap()
}

impl GitHub {
    /// The rate limit set for `step`, once.
    fn limited(&mut self, step: TokenStep) -> Option<FakeResponse> {
        self.limit_token.take_if(|limited| *limited == step)?;
        Some(
            FakeResponse::default()
                .status(429)
                .header("retry-after", "300")
                .json(json!({"message": "API rate limit exceeded"})),
        )
    }

    fn installation(&mut self) -> FakeResponse {
        self.limited(TokenStep::Lookup)
            .unwrap_or_else(|| FakeResponse::default().json(json!({"id": 42})))
    }

    fn mint(&mut self, body: Value) -> FakeResponse {
        if let Some(limited) = self.limited(TokenStep::Mint) {
            return limited;
        }
        let wanted = body["permissions"].clone();
        self.mints.push(body);
        let wanted_names = wanted.as_object().unwrap();
        if wanted_names
            .keys()
            .any(|name| !self.grants.contains(&name.as_str()))
        {
            return FakeResponse::default().status(422).json(json!({
                "message": "The permissions requested are not granted to this installation."
            }));
        }
        // The token names what it may read, so an answer can depend on it.
        let names: Vec<&str> = wanted_names.keys().map(String::as_str).collect();
        FakeResponse::default().status(201).json(json!({
            "token": format!("ghs_{}", names.join("_")),
            "expires_at": (Utc::now() + TimeDelta::minutes(59)).to_rfc3339(),
            "permissions": wanted,
        }))
    }

    fn graphql(&mut self, token: &str, body: &Value) -> FakeResponse {
        let read = match body["operationName"].as_str().unwrap() {
            "OrbitInstallationPrListPage" if body["variables"]["states"][0] == "OPEN" => Read::Open,
            "OrbitInstallationPrListPage" => Read::Closed,
            _ => Read::Pull(body["variables"]["number"].as_i64().unwrap()),
        };
        self.reads.push((Instant::now(), read.clone()));
        if let Some((status, message)) = self.refuse {
            return FakeResponse::default()
                .status(status)
                .json(json!({"message": message}));
        }
        if self.limit.as_ref() == Some(&read) {
            self.limit = None;
            return FakeResponse::default().header("retry-after", "300").json(
                json!({"errors": [{"type": "RATE_LIMITED", "message": "API rate limit exceeded"}]}),
            );
        }
        // In a private repository the rollup resolves only for a token that may read the commit and its checks.
        let readable = ["contents", "checks", "statuses"]
            .iter()
            .all(|name| token.contains(name));
        let detail = body["operationName"] == "OrbitInstallationPrDetail";
        let (pull_requests, pull_request) = match &read {
            Read::Open => (
                json!([self.pull(1, readable), self.pull(2, readable)]),
                json!(null),
            ),
            Read::Closed => (json!([]), json!(null)),
            Read::Pull(number) => (json!([]), self.pull(*number, readable)),
        };
        let mut answer = json!({"data": {"repository": {
            "databaseId": REPOSITORY, "nameWithOwner": "client/app",
            "pullRequests": {"pageInfo": {"hasNextPage": false}, "nodes": pull_requests},
            "pullRequest": pull_request,
        }}});
        if !readable && read != Read::Closed {
            answer["errors"] = json!([{
                "type": "FORBIDDEN",
                "path": ["repository", "pullRequest", "commits", "nodes", 0, "commit", "statusCheckRollup"],
                "message": format!("Resource not accessible by integration for {token}abcdefghijklmnopqrstuvwxyz"),
                "raw": "raw-github-body",
            }]);
        } else if detail && !token.contains("actions") {
            answer["errors"] =
                json!([{"type": "FORBIDDEN", "message": "workflowRun needs actions"}]);
        }
        FakeResponse::default().json(answer)
    }

    fn pull(&self, number: i64, readable: bool) -> Value {
        let counts: Vec<Value> = self
            .runs
            .iter()
            .map(|(state, count)| json!({"state": state, "count": count}))
            .collect();
        let rollup = json!({"state": self.state, "contexts": {
            "checkRunCountsByState": counts, "statusContextCountsByState": [],
            "nodes": [{"__typename": "CheckRun", "name": "ci", "status": "COMPLETED", "conclusion": "SUCCESS"}],
        }});
        json!({
            "id": format!("PR_{number}"), "number": number, "title": "Cart", "state": "OPEN",
            "url": format!("https://github.com/client/app/pull/{number}"),
            "headRefName": format!("feat-{number}"), "headRefOid": self.head, "baseRefName": "main",
            "createdAt": "2026-12-24T10:00:00Z", "updatedAt": "2026-12-24T10:00:00Z",
            "commits": {"nodes": [{"commit": {
                "oid": self.head, "statusCheckRollup": if readable { rollup } else { Value::Null },
            }}]},
        })
    }
}

/// The observer's loop, driven by the test.
struct Loop {
    observer: PrObserver,
    cache: ReadCache,
    tick: Instant,
    /// Passes that stored a visible change. Each publishes one `pull_request.invalidated`.
    published: usize,
    project: i64,
    github: Shared,
    _http: Box<dyn std::any::Any>,
}

impl Loop {
    async fn start() -> Self {
        store_app_with_secret(TEST_KEY, None).await;
        let project = projects::insert_project(
            &ProjectFields {
                name: "App".into(),
                slug: "app".into(),
                code: "AP".into(),
                kind: "app".into(),
                repository_url: Some("https://github.com/client/app".into()),
                repository_identity: Some("github.com/client/app".into()),
                source_access: "github_app".into(),
                default_branch: Some("main".into()),
                root: None,
                node: None,
                instructions: None,
                mail: orbit_proto::DevelopmentMail::default(),
                php_version: None,
                bun_version: None,
            },
            Utc::now(),
        )
        .await
        .unwrap();
        let github = Arc::new(Mutex::new(GitHub {
            reads: Vec::new(),
            mints: Vec::new(),
            grants: vec!["pull_requests", "contents", "checks", "statuses", "actions"],
            head: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            state: "PENDING",
            runs: BTreeMap::from([("SUCCESS", 4), ("IN_PROGRESS", 3)]),
            limit: None,
            limit_token: None,
            refuse: None,
        }));
        let (lookups, mints, reads) = (
            Arc::clone(&github),
            Arc::clone(&github),
            Arc::clone(&github),
        );
        let json = |req: &Request| serde_json::from_slice::<Value>(req.body()).unwrap();
        let http = client::fake()
            .with(
                "api.github.com/repos/client/app/installation",
                move |_: &Request| lock(&lookups).installation(),
            )
            .with(
                "api.github.com/repos/client/app/pulls/1",
                FakeResponse::default().body("diff --git a/a b/a"),
            )
            .with(
                "api.github.com/repos/client/app/commits/*",
                json!({"files": []}),
            )
            .with(
                "api.github.com/app/installations/42/access_tokens",
                move |req: &Request| lock(&mints).mint(json(req)),
            )
            .with("api.github.com/graphql", move |req: &Request| {
                let token = req.headers()["authorization"].to_str().unwrap().to_owned();
                lock(&reads).graphql(&token, &json(req))
            })
            .prevent_stray_requests();
        let (base, started) = (Utc::now(), Instant::now());
        let clock = Arc::new(move || base + TimeDelta::from_std(started.elapsed()).unwrap());
        // The shared client holds requests back until a limit's retry time, so it lives on the same clock.
        orbit_github_api::GitHubApi::resolve_current()
            .await
            .set_clock(clock.clone());
        Self {
            observer: PrObserver::new(clock),
            cache: ReadCache::default(),
            tick: started,
            published: 0,
            project: project.id,
            github,
            _http: Box::new(http),
        }
    }

    /// Runs the loop for `span`. The clock stands still during a wait and jumps to its end, so only the work takes time.
    async fn run(&mut self, span: Duration) {
        let end = Instant::now() + span;
        loop {
            tokio::time::pause();
            let woke = tokio::select! {
                biased;
                () = self.observer.wait(self.tick) => true,
                () = tokio::time::sleep_until(end) => false,
            };
            tokio::time::resume();
            if !woke {
                return;
            }
            let changed = self.observer.pass(&mut self.tick, API, &self.cache).await;
            self.published += usize::from(changed > 0);
        }
    }

    /// The reads since the last call.
    fn reads(&self) -> Vec<Read> {
        lock(&self.github)
            .reads
            .drain(..)
            .map(|(_, read)| read)
            .collect()
    }

    /// The listed `checksState` and counts of #1.
    async fn checks(&self) -> (Option<String>, Option<(i64, i64)>) {
        let page = store::list_pull_requests(&ListFilter {
            limit: 10,
            ..ListFilter::default()
        })
        .await
        .unwrap();
        let entry = page.entries.into_iter().find(|e| e.number == 1).unwrap();
        (
            entry.checks_state,
            entry.check_counts.map(|c| (c.passed, c.total)),
        )
    }

    async fn rows(&self) -> usize {
        store::open_numbers(self.project, REPOSITORY)
            .await
            .unwrap()
            .len()
    }

    async fn paused(&self) -> bool {
        store::list_sources()
            .await
            .unwrap()
            .iter()
            .any(|source| source.state == SourceState::RateLimited)
    }
}

fn known(state: &str, passed: i64, total: i64) -> (Option<String>, Option<(i64, i64)>) {
    (Some(state.to_owned()), Some((passed, total)))
}

/// Before the fix no read asked for `contents`, and every rollup of a private repository came back as null.
#[laravel::test(app = crate::app::testing)]
async fn list_summary_and_detail_reads_see_a_private_repositorys_checks(_app: Application) {
    let mut run = Loop::start().await;
    run.run(MINUTE).await;
    assert_eq!(run.reads(), [Read::Open, Read::Closed]);
    assert_eq!(run.checks().await, known("pending", 4, 7));

    lock(&run.github).runs = BTreeMap::from([("SUCCESS", 7)]);
    lock(&run.github).state = "SUCCESS";
    run.observer.hint_pr(REPOSITORY, "client/app", 1);
    run.run(MINUTE).await;
    assert_eq!(run.reads(), [Read::Pull(1)]);
    assert_eq!(run.checks().await, known("passing", 7, 7));

    let repository = Repository::parse("client/app").unwrap();
    let detail = fetch_pr_detail(
        &run.cache,
        &DetailCache::default(),
        API,
        run.project,
        &repository,
        1,
    )
    .await
    .unwrap();
    assert_eq!(detail["checks"][0]["name"], "ci");

    // Each token holds its one repository, only reads, and nothing the reads do not need.
    let read =
        json!({"pull_requests": "read", "contents": "read", "checks": "read", "statuses": "read"});
    let mut with_actions = read.clone();
    with_actions["actions"] = json!("read");
    assert_eq!(
        lock(&run.github).mints,
        [
            json!({"repositories": ["app"], "permissions": read}),
            json!({"repositories": ["app"], "permissions": with_actions}),
        ]
    );
}

#[laravel::test(app = crate::app::testing)]
async fn a_rollup_github_cannot_resolve_keeps_the_checks_of_its_head_commit(_app: Application) {
    use tracing::instrument::WithSubscriber as _;

    let mut run = Loop::start().await;
    run.run(MINUTE).await;
    run.published = 0;
    // Keeps the log callsites enabled when another test runs without a subscriber.
    let _silent = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
    let logs = crate::api::pull_requests::tests::CaptureLogs::default();

    // The installation no longer grants `contents`: the reads go on without the checks.
    lock(&run.github).grants.retain(|name| *name != "contents");
    run.cache.clear();
    run.observer.hint_pr(REPOSITORY, "client/app", 1);
    run.run(2 * PERIOD).with_subscriber(logs.clone()).await;
    assert_eq!(run.checks().await, known("pending", 4, 7));
    assert_eq!(run.published, 0);

    lock(&run.github).head = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    run.observer.hint_pr(REPOSITORY, "client/app", 1);
    run.run(MINUTE).with_subscriber(logs.clone()).await;
    assert_eq!(run.checks().await, (None, None));
    assert_eq!((run.published, run.rows().await), (1, 2));

    let logs = logs.snapshot();
    assert!(logs.contains("partial errors") && logs.contains("may lack a permission"));
    assert!(!logs.contains("ghs_") && !logs.contains("raw-github-body"));
}

#[laravel::test(app = crate::app::testing)]
async fn staggered_check_events_share_reads_and_end_on_the_final_counts(_app: Application) {
    let mut run = Loop::start().await;
    lock(&run.github).runs = BTreeMap::from([("IN_PROGRESS", 20)]);
    run.run(MINUTE).await;
    run.reads();
    run.published = 0;
    let head = lock(&run.github).head;

    // One completion a second. GitHub names the pull request or only its head commit; both are the same one.
    for done in 1..=20 {
        lock(&run.github).runs = BTreeMap::from([("SUCCESS", done), ("IN_PROGRESS", 20 - done)]);
        run.observer.hint_head(REPOSITORY, head);
        run.observer.hint_pr(REPOSITORY, "client/app", 1);
        run.run(Duration::from_secs(1)).await;
    }
    run.run(MINUTE).await;
    let reads = run.reads();
    let of_first = reads.iter().filter(|read| **read == Read::Pull(1)).count();
    assert!((3..=5).contains(&of_first), "{reads:?}");
    assert!(run.published <= of_first, "{}", run.published);
    assert_eq!(run.checks().await, known("pending", 20, 20));

    // A count alone is a change, and an event that changes nothing publishes nothing.
    run.published = 0;
    lock(&run.github).runs = BTreeMap::from([("SUCCESS", 20), ("QUEUED", 1)]);
    for _ in 0..2 {
        run.observer.hint_pr(REPOSITORY, "client/app", 1);
        run.run(MINUTE).await;
        assert_eq!(run.published, 1);
    }
    assert_eq!(run.checks().await, known("pending", 20, 21));
}

#[laravel::test(app = crate::app::testing)]
async fn the_safety_sync_keeps_its_period_under_constant_hints(_app: Application) {
    let mut run = Loop::start().await;
    for _ in 0..31 {
        run.observer.hint_pr(REPOSITORY, "client/app", 1);
        run.run(MINUTE).await;
    }
    let github = lock(&run.github);
    let syncs: Vec<Instant> = github
        .reads
        .iter()
        .filter(|(_, read)| *read == Read::Open)
        .map(|(at, _)| *at)
        .collect();
    assert_eq!(syncs.len(), 4);
    for pair in syncs.windows(2) {
        let gap = pair[1] - pair[0];
        assert!(
            gap + Duration::from_secs(10) > PERIOD && gap < PERIOD + Duration::from_secs(10),
            "{gap:?}"
        );
    }
    assert!(github.reads.iter().any(|(_, read)| *read == Read::Pull(1)));
}

#[laravel::test(app = crate::app::testing)]
async fn a_limited_first_page_pauses_a_project_that_never_synced(_app: Application) {
    let mut run = Loop::start().await;
    // The very first page, before the Project has a source.
    lock(&run.github).limit = Some(Read::Open);
    run.run(MINUTE).await;
    assert_eq!(run.reads(), [Read::Open]);
    run.observer.refresh_all();
    run.observer.refresh_pr(run.project, 2);
    run.run(3 * MINUTE).await;
    assert_eq!(run.reads(), []);
    run.run(2 * MINUTE).await;
    assert_eq!(run.reads(), [Read::Open, Read::Closed]);
    assert_eq!(run.rows().await, 2);
    assert!(!run.paused().await);
}

/// Hinted work waits out a rate limit that `limited` hits, then runs as `resumed`.
async fn holds_hinted_work(limited: Read, resumed: &[Read]) {
    let mut run = Loop::start().await;
    if limited != Read::Closed {
        run.run(MINUTE).await;
        run.reads();
        run.observer.hint_pr(REPOSITORY, "client/app", 1);
    }
    lock(&run.github).limit = Some(limited.clone());
    run.run(MINUTE).await;
    assert_eq!(run.reads().last(), Some(&limited));
    assert!(run.paused().await);
    assert_eq!(run.rows().await, 2);

    lock(&run.github).runs = BTreeMap::from([("SUCCESS", 7)]);
    run.observer.hint_pr(REPOSITORY, "client/app", 1);
    run.observer.hint_pr(REPOSITORY, "client/app", 2);
    run.run(2 * MINUTE).await;
    assert_eq!(run.reads(), []);
    run.run(3 * MINUTE).await;
    assert_eq!(run.reads(), resumed);
    assert_eq!(run.checks().await, known("pending", 7, 7));
    assert!(!run.paused().await);
}

#[laravel::test(app = crate::app::testing)]
async fn a_limited_closed_page_holds_the_hinted_work(_app: Application) {
    holds_hinted_work(Read::Closed, &[Read::Open, Read::Closed]).await;
}

#[laravel::test(app = crate::app::testing)]
async fn a_limited_hinted_read_holds_the_hinted_work(_app: Application) {
    holds_hinted_work(Read::Pull(1), &[Read::Pull(1), Read::Pull(2)]).await;
}

/// #99 is on neither recovery page, so only its own hint can lead to it.
#[laravel::test(app = crate::app::testing)]
async fn a_hint_for_a_project_that_never_synced_outlasts_its_pause(_app: Application) {
    let mut run = Loop::start().await;
    lock(&run.github).limit = Some(Read::Open);
    run.run(MINUTE).await;
    assert!(store::list_sources().await.unwrap().is_empty());
    run.observer.hint_pr(REPOSITORY, "Client/App", 99);
    // Another repository the App is installed on belongs to no Project.
    run.observer.hint_pr(902, "client/other", 5);
    run.run(3 * MINUTE).await;
    assert_eq!(run.reads(), [Read::Open]);
    run.run(2 * MINUTE).await;
    assert_eq!(run.reads(), [Read::Open, Read::Closed, Read::Pull(99)]);
    assert_eq!(run.rows().await, 3);
}

/// The first token of a start, limited at `step`. No webhook helps the recovery.
async fn recovers_a_limited_start(step: TokenStep) {
    let mut run = Loop::start().await;
    lock(&run.github).limit_token = Some(step);
    run.run(4 * MINUTE).await;
    assert_eq!(run.reads(), []);
    run.run(2 * MINUTE).await;
    assert_eq!(run.reads(), [Read::Open, Read::Closed]);
    assert_eq!(run.rows().await, 2);
}

#[laravel::test(app = crate::app::testing)]
async fn a_limited_installation_lookup_at_startup_recovers(_app: Application) {
    recovers_a_limited_start(TokenStep::Lookup).await;
}

#[laravel::test(app = crate::app::testing)]
async fn a_limited_mint_at_startup_recovers(_app: Application) {
    recovers_a_limited_start(TokenStep::Mint).await;
}

/// The hint that meets the expired token after 45 minutes, limited at `step`.
async fn recovers_a_limited_renewal(step: TokenStep) {
    let mut run = Loop::start().await;
    run.run(46 * MINUTE).await;
    run.reads();
    assert_eq!(lock(&run.github).mints.len(), 1);
    lock(&run.github).limit_token = Some(step);
    run.observer.hint_pr(REPOSITORY, "client/app", 99);
    run.run(MINUTE).await;
    assert_eq!(lock(&run.github).limit_token, None);
    assert!(run.paused().await);
    assert_eq!(run.rows().await, 2);
    run.run(3 * MINUTE).await;
    assert_eq!(run.reads(), []);
    run.run(3 * MINUTE).await;
    assert_eq!(run.reads(), [Read::Open, Read::Closed, Read::Pull(99)]);
    assert!(!run.paused().await);
}

#[laravel::test(app = crate::app::testing)]
async fn a_limited_installation_lookup_at_renewal_keeps_the_hint(_app: Application) {
    recovers_a_limited_renewal(TokenStep::Lookup).await;
}

#[laravel::test(app = crate::app::testing)]
async fn a_limited_mint_at_renewal_keeps_the_hint(_app: Application) {
    recovers_a_limited_renewal(TokenStep::Mint).await;
}

/// No read without a check rollup asks for the rollup's permissions.
#[laravel::test(app = crate::app::testing)]
async fn diff_and_activity_reads_ask_only_for_what_they_read(_app: Application) {
    let run = Loop::start().await;
    let repository = Repository::parse("client/app").unwrap();
    let diff = async |commit| {
        let params = DiffParams {
            project_id: run.project,
            number: 1,
            commit,
            cursor: None,
        };
        fetch_pr_diff(
            &ReadCache::default(),
            &DetailCache::default(),
            API,
            &repository,
            params,
        )
        .await
        .unwrap();
    };
    diff(None).await;
    diff(Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")).await;
    fetch_pr_activity(
        &ReadCache::default(),
        &DetailCache::default(),
        API,
        run.project,
        &repository,
        1,
    )
    .await
    .unwrap();
    let with_commits = json!({"repositories": ["app"], "permissions": {"pull_requests": "read", "contents": "read"}});
    assert_eq!(
        lock(&run.github).mints,
        [
            json!({"repositories": ["app"], "permissions": {"pull_requests": "read"}}),
            with_commits.clone(),
            with_commits,
        ]
    );
}

#[laravel::test(app = crate::app::testing)]
async fn a_secondary_limit_without_a_header_keeps_the_rows(_app: Application) {
    let mut run = Loop::start().await;
    run.run(MINUTE).await;
    // A secondary limit without a header looks like a refusal by its status alone.
    lock(&run.github).refuse = Some((403, "You have exceeded a secondary rate limit."));
    run.observer.hint_pr(REPOSITORY, "client/app", 1);
    run.run(Duration::from_secs(30)).await;
    assert!(run.paused().await);
    assert_eq!(run.rows().await, 2);
}

#[laravel::test(app = crate::app::testing)]
async fn a_refused_token_removes_the_projects_rows(_app: Application) {
    let mut run = Loop::start().await;
    run.run(MINUTE).await;
    run.published = 0;
    lock(&run.github).refuse = Some((401, "Bad credentials"));
    run.observer.hint_pr(REPOSITORY, "client/app", 1);
    run.run(MINUTE).await;
    assert_eq!((run.rows().await, run.published), (0, 1));
    assert!(store::list_sources().await.unwrap().is_empty());
}
