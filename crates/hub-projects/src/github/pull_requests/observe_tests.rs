//! The observer against a recorded private repository, on tokio's clock: time only passes while the loop waits.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use laravel::Application;
use laravel::http::client::{self, FakeResponse, Request};
use orbit_hub_test_support::github::{TEST_KEY, store_app_with_secret};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::{PERIOD, PrObserver, QUEUE_PAGES};
use crate::api::github::pr_hints;
use crate::db::{
    projects::{self, ProjectFields},
    pull_requests::{self as store, Change, ListFilter, SourceState},
};
use crate::github::Repository;
use crate::github::pull_requests::{
    DetailCache, DiffParams, PrReadError, cache::View, fetch_pr_activity, fetch_pr_detail,
    fetch_pr_diff,
};
use crate::github::read_cache::ReadCache;

const API: &str = "https://api.github.com";
const REPOSITORY: i64 = 901;
const MINUTE: Duration = Duration::from_secs(60);
const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER_HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const THIRD_HEAD: &str = "cccccccccccccccccccccccccccccccccccccccc";

/// One read GitHub got.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Read {
    Open,
    Closed,
    /// The summary of one pull request.
    Pull(i64),
    Detail(i64),
    Activity(i64),
    /// The diff of #1.
    Diff,
    /// The diff of one commit.
    Commit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenStep {
    Lookup,
    Mint,
}

/// `client/app`, a private repository with open pull requests #1 and #2.
struct GitHub {
    reads: Vec<(Instant, Read)>,
    lookups: usize,
    /// The body of every token request.
    mints: Vec<Value>,
    /// What the installation lets a token hold.
    grants: Vec<&'static str>,
    head: &'static str,
    /// The head of `main`, and when it was pushed.
    main: (&'static str, &'static str),
    /// The heads of the pull requests that are not at `head`.
    heads: BTreeMap<i64, &'static str>,
    /// Runs when GitHub gets such a read, before it answers.
    during: Option<(Read, Box<dyn FnOnce() + Send>)>,
    /// The next such read loses its connection.
    dropped: Option<Read>,
    state: &'static str,
    runs: BTreeMap<&'static str, i64>,
    /// Fields that replace those of every pull request.
    fields: Value,
    /// Fields that replace those of one pull request. One that is not `OPEN` leaves the open list.
    each: BTreeMap<i64, Value>,
    /// The merge queue entry of this pull request answers with an error.
    withheld: Option<i64>,
    /// GitHub fails to tell whether this pull request is queued, and leaves all of it out.
    gap: Option<i64>,
    /// GitHub refuses every open list and every summary because of the merge queue, without any data.
    rejected: bool,
    /// How many open pull requests one page of the list holds.
    page: usize,
    /// The checks of the head commit, one by one.
    contexts: Value,
    diff: &'static str,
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
        self.lookups += 1;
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
            operation => {
                let number = body["variables"]["number"].as_i64().unwrap();
                match operation {
                    "OrbitInstallationPrDetail" => Read::Detail(number),
                    "OrbitInstallationPrActivity" => Read::Activity(number),
                    _ => Read::Pull(number),
                }
            }
        };
        self.reads.push((Instant::now(), read.clone()));
        if let Some((_, event)) = self.during.take_if(|(during, _)| *during == read) {
            event();
        }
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
        if self.rejected && matches!(read, Read::Open | Read::Pull(_)) {
            let message = "mergeQueueEntry refused for ghs_SyntheticQueueToken1234567890abcd";
            return FakeResponse::default().json(json!({"data": null, "errors": [
                {"type": "FORBIDDEN", "message": message},
            ]}));
        }
        // In a private repository the rollup resolves only for a token that may read the commit and its checks.
        let readable = ["contents", "checks", "statuses"]
            .iter()
            .all(|name| token.contains(name));
        let detail = matches!(read, Read::Detail(_));
        let (mut more, mut end) = (false, 0);
        let (pull_requests, pull_request) = match &read {
            Read::Open => {
                let open = self.open(readable);
                let open = open.as_array().unwrap();
                let after = body["variables"]["after"].as_str();
                let start = after.map_or(0, |after| after.parse().unwrap());
                end = open.len().min(start + self.page);
                more = end < open.len();
                (json!(open[start..end]), json!(null))
            }
            Read::Closed => (json!([]), json!(null)),
            Read::Pull(number) | Read::Detail(number) | Read::Activity(number) => {
                (json!([]), self.pull(*number, readable))
            }
            Read::Diff | Read::Commit => unreachable!("a diff is no GraphQL read"),
        };
        let mut answer = json!({"data": {"repository": {
            "databaseId": REPOSITORY, "nameWithOwner": "client/app", "pushedAt": self.main.1,
            "defaultBranchRef": {"name": "main", "target": readable.then(|| json!({"oid": self.main.0}))},
            "pullRequests": {"pageInfo": {"hasNextPage": more, "endCursor": end.to_string()}, "nodes": pull_requests},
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
        let withheld = self.withheld.and_then(|withheld| match &read {
            Read::Open => {
                let nodes = answer["data"]["repository"]["pullRequests"]["nodes"].as_array()?;
                let row = nodes.iter().position(|pull| pull["number"] == withheld)?;
                Some(json!([
                    "repository",
                    "pullRequests",
                    "nodes",
                    row,
                    "mergeQueueEntry"
                ]))
            }
            Read::Pull(number) | Read::Detail(number) if *number == withheld => {
                Some(json!(["repository", "pullRequest", "mergeQueueEntry"]))
            }
            _ => None,
        });
        if let Some(gap) = self.gap {
            let repository = &mut answer["data"]["repository"];
            let path = match &read {
                Read::Open => {
                    let nodes = repository["pullRequests"]["nodes"].as_array_mut().unwrap();
                    let row = nodes.iter().position(|pull| pull["number"] == gap);
                    row.map(|row| {
                        nodes[row] = Value::Null;
                        json!(["repository", "pullRequests", "nodes", row, "isInMergeQueue"])
                    })
                }
                Read::Pull(number) | Read::Detail(number) if *number == gap => {
                    repository["pullRequest"] = Value::Null;
                    Some(json!(["repository", "pullRequest", "isInMergeQueue"]))
                }
                _ => None,
            };
            if let Some(path) = path {
                let message = "Timed out for ghs_SyntheticQueueToken1234567890abcd";
                answer["errors"] = json!([{"type": "INTERNAL", "path": path, "message": message}]);
            }
        }
        if let Some(path) = withheld {
            answer["errors"] = json!([{"type": "INTERNAL", "path": path, "message": "Timed out"}]);
        }
        FakeResponse::default().json(answer)
    }

    /// The open pull requests, #1 and #2 and those with fields of their own.
    fn open(&self, readable: bool) -> Value {
        let numbers: BTreeSet<i64> = [1, 2]
            .into_iter()
            .chain(self.each.keys().copied())
            .collect();
        let pulls = numbers.iter().map(|number| self.pull(*number, readable));
        // Fields for every pull request leave the list as it is.
        let ended = |number: &Value| {
            let own = number.as_i64().and_then(|number| self.each.get(&number));
            own.and_then(|own| own.get("state"))
                .is_some_and(|state| state != "OPEN")
        };
        pulls.filter(|pull| !ended(&pull["number"])).collect()
    }

    /// Puts pull requests at these positions in the merge queue of their base branch, and takes the others out.
    fn line_up(&mut self, positions: &[(i64, i64)]) {
        for (number, own) in &mut self.each {
            let position = positions.iter().find(|(queued, _)| queued == number);
            own["isInMergeQueue"] = json!(position.is_some());
            own["mergeQueueEntry"] = json!(position.map(|(_, at)| json!({"position": at})));
        }
    }

    fn pull(&self, number: i64, readable: bool) -> Value {
        let head = self.heads.get(&number).copied().unwrap_or(self.head);
        let counts: Vec<Value> = self
            .runs
            .iter()
            .map(|(state, count)| json!({"state": state, "count": count}))
            .collect();
        let rollup = json!({"state": self.state, "contexts": {
            "checkRunCountsByState": counts, "statusContextCountsByState": [],
            "nodes": self.contexts,
        }});
        let mut pull = json!({
            "id": format!("PR_{number}"), "number": number, "title": "Cart", "state": "OPEN",
            "url": format!("https://github.com/client/app/pull/{number}"),
            "headRefName": format!("feat-{number}"), "headRefOid": head, "baseRefName": "main",
            "createdAt": "2026-12-24T10:00:00Z", "updatedAt": "2026-12-24T10:00:00Z",
            "isInMergeQueue": false, "mergeQueueEntry": null,
            "commits": {"nodes": [{"commit": {
                "oid": head, "statusCheckRollup": if readable { rollup } else { Value::Null },
            }}]},
        });
        for (name, value) in self.fields.as_object().unwrap() {
            pull[name] = value.clone();
        }
        let own = self.each.get(&number).and_then(Value::as_object);
        for (name, value) in own.into_iter().flatten() {
            pull[name] = value.clone();
        }
        pull
    }

    fn diff(&mut self) -> FakeResponse {
        self.reads.push((Instant::now(), Read::Diff));
        FakeResponse::default().body(self.diff)
    }
}

/// The observer's loop, driven by the test.
struct Loop {
    observer: Arc<PrObserver>,
    cache: ReadCache,
    tick: Instant,
    /// How many `pull_request.invalidated` the observer published.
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
            lookups: 0,
            mints: Vec::new(),
            grants: vec![
                "pull_requests",
                "merge_queues",
                "contents",
                "checks",
                "statuses",
                "actions",
            ],
            head: HEAD,
            main: (HEAD, "2027-01-01T10:00:00Z"),
            heads: BTreeMap::new(),
            during: None,
            dropped: None,
            state: "PENDING",
            runs: BTreeMap::from([("SUCCESS", 4), ("IN_PROGRESS", 3)]),
            fields: json!({}),
            each: BTreeMap::new(),
            withheld: None,
            gap: None,
            rejected: false,
            page: 50,
            contexts: json!([check("COMPLETED", json!("SUCCESS"))]),
            diff: "diff --git a/a b/a",
            limit: None,
            limit_token: None,
            refuse: None,
        }));
        let [lookups, mints, reads, diffs, commits] = std::array::from_fn(|_| Arc::clone(&github));
        let json = |req: &Request| serde_json::from_slice::<Value>(req.body()).unwrap();
        let http = client::fake()
            .with(
                "api.github.com/repos/client/app/installation",
                move |_: &Request| lock(&lookups).installation(),
            )
            .with(
                "api.github.com/repos/client/app/pulls/1",
                move |_: &Request| lock(&diffs).diff(),
            )
            .with(
                "api.github.com/repos/client/app/commits/*",
                move |_: &Request| {
                    lock(&commits).reads.push((Instant::now(), Read::Commit));
                    FakeResponse::default().json(json!({"files": []}))
                },
            )
            .with(
                "api.github.com/app/installations/42/access_tokens",
                move |req: &Request| lock(&mints).mint(json(req)),
            )
            .with("api.github.com/graphql", move |req: &Request| {
                let token = req.headers()["authorization"].to_str().unwrap().to_owned();
                let mut github = lock(&reads);
                let answer = github.graphql(&token, &json(req));
                let read = github.reads.last().map(|(_, read)| read.clone());
                if github.dropped.is_some() && github.dropped == read {
                    github.dropped = None;
                    return client::failed_connection();
                }
                answer.into()
            })
            .prevent_stray_requests();
        let (base, started) = (Utc::now(), Instant::now());
        let clock = Arc::new(move || base + TimeDelta::from_std(started.elapsed()).unwrap());
        // The shared client holds requests back until a limit's retry time, so it lives on the same clock.
        orbit_github_api::GitHubApi::resolve_current()
            .await
            .set_clock(clock.clone());
        Self {
            observer: Arc::new(PrObserver::new(clock)),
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
            self.published += self.observer.pass(&mut self.tick, API, &self.cache).await;
        }
    }

    /// Delivers a webhook of the repository, as the Hub's receiver does once it recorded it.
    fn deliver(&self, event: &str, mut body: Value) {
        body["repository"] = json!({"id": REPOSITORY, "full_name": "client/app"});
        pr_hints::hint(&self.observer, event, body.to_string().as_bytes());
    }

    async fn detail(&self) -> Result<Value, PrReadError> {
        let (cache, repository) = (self.observer.detail_cache(), repository());
        fetch_pr_detail(&self.cache, cache, API, self.project, &repository, 1).await
    }

    async fn diff(&self, commit: Option<&str>) -> Value {
        let params = DiffParams {
            project_id: self.project,
            number: 1,
            commit,
            cursor: None,
        };
        let cache = self.observer.detail_cache();
        fetch_pr_diff(&self.cache, cache, API, &repository(), params)
            .await
            .unwrap()
    }

    /// Opens every view of #1 anew, so none expires soon, and starts to count.
    async fn warm(&mut self) {
        self.observer.detail_cache().clear();
        self.open().await;
        self.reads();
        self.published = 0;
    }

    /// Runs the loop for `span` a quarter of a second at a time, with a reader that opens the detail of #1 again on every
    /// notice. Returns what GitHub got.
    async fn follow(&mut self, span: Duration) -> Vec<Read> {
        self.watch(span, false).await
    }

    /// [`Self::follow`] with a reader that opens `every` view.
    async fn watch(&mut self, span: Duration, every: bool) -> Vec<Read> {
        let step = Duration::from_millis(250);
        for _ in 0..span.as_millis() / step.as_millis() {
            let published = self.published;
            self.run(step).await;
            if self.published > published && every {
                self.open().await;
            } else if self.published > published {
                self.detail().await.unwrap();
            }
        }
        self.reads()
    }

    /// What an open view of #1 shows: its detail, its activity, its diff and the diff of one commit.
    async fn open(&self) -> [Value; 4] {
        let (cache, repository) = (self.observer.detail_cache(), repository());
        let activity = fetch_pr_activity(&self.cache, cache, API, self.project, &repository, 1);
        [
            self.detail().await.unwrap(),
            activity.await.unwrap(),
            self.diff(None).await,
            self.diff(Some(OTHER_HEAD)).await,
        ]
    }

    /// The listed row of #1, without the time it was read at.
    async fn row(&self) -> Value {
        let entry = store::find_by_repository_and_number("client/app", 1);
        let mut row = serde_json::to_value(entry.await.unwrap().unwrap()).unwrap();
        row.as_object_mut().unwrap().remove("syncedAt");
        row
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

fn repository() -> Repository {
    Repository::parse("client/app").unwrap()
}

/// The check run `ci`.
fn check(status: &str, conclusion: Value) -> Value {
    json!({"__typename": "CheckRun", "name": "ci", "status": status, "conclusion": conclusion})
}

fn known(state: &str, passed: i64, total: i64) -> (Option<String>, Option<(i64, i64)>) {
    (Some(state.to_owned()), Some((passed, total)))
}

/// Each sync tells where the default branch is, so a missed `push` is made up for. The last push counts, whoever tells of it and
/// whichever commit it left the branch at.
#[laravel::test(app = crate::app::testing)]
async fn a_sync_and_a_push_tell_the_head_of_the_default_branch(_app: Application) {
    use crate::db::branch_heads::{known, learn_push};

    let mut observer = Loop::start().await;
    let push = async |branch: &str, head: &str, time: &str| {
        let pushed_at = chrono::DateTime::parse_from_rfc3339(time)
            .unwrap()
            .timestamp();
        let body = json!({"ref": format!("refs/heads/{branch}"), "after": head, "repository": {
            "full_name": "Client/App", "default_branch": "main", "pushed_at": pushed_at,
        }});
        learn_push(body.to_string().as_bytes()).await.unwrap();
    };
    let main = async || known("client/app", "main").await.unwrap();
    assert_eq!(main().await, None);
    observer.run(Duration::from_secs(1)).await;
    assert_eq!(main().await.as_deref(), Some(HEAD));

    push("main", OTHER_HEAD, "2027-01-01T11:00:00Z").await;
    assert_eq!(main().await.as_deref(), Some(OTHER_HEAD));
    // A delivery from before, and an answer that GitHub gave before.
    push("main", HEAD, "2027-01-01T09:00:00Z").await;
    observer.run(PERIOD).await;
    assert_eq!(main().await.as_deref(), Some(OTHER_HEAD));

    // The branch went back, and no webhook told.
    lock(&observer.github).main = (HEAD, "2027-01-01T12:00:00Z");
    observer.run(PERIOD).await;
    assert_eq!(main().await.as_deref(), Some(HEAD));
    // No other branch is kept, and nothing of a branch that is gone.
    push("feature", OTHER_HEAD, "2027-01-01T13:00:00Z").await;
    push("main", &"0".repeat(40), "2027-01-01T13:00:00Z").await;
    assert_eq!(known("client/app", "feature").await.unwrap(), None);
    assert_eq!(main().await.as_deref(), Some(HEAD));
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
    run.observer
        .hint_pr(REPOSITORY, "client/app", 1, Change::Checks, None);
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
    let read = json!({"pull_requests": "read", "merge_queues": "read", "contents": "read", "checks": "read",
                      "statuses": "read"});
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
    run.observer
        .hint_pr(REPOSITORY, "client/app", 1, Change::Checks, None);
    run.run(2 * PERIOD).with_subscriber(logs.clone()).await;
    assert_eq!(run.checks().await, known("pending", 4, 7));
    // Only the hint is announced: the stored rows stayed the same.
    assert_eq!(run.published, 1);
    run.published = 0;

    lock(&run.github).head = OTHER_HEAD;
    run.observer
        .hint_pr(REPOSITORY, "client/app", 1, Change::Checks, None);
    run.run(MINUTE).with_subscriber(logs.clone()).await;
    assert_eq!(run.checks().await, (None, None));
    assert_eq!((run.published, run.rows().await), (1, 2));

    let logs = logs.snapshot();
    assert!(logs.contains("partial errors"));
    assert_eq!(logs.matches("may lack a permission").count(), 1);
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
        run.observer
            .hint_pr(REPOSITORY, "client/app", 1, Change::Checks, None);
        run.run(Duration::from_secs(1)).await;
    }
    run.run(MINUTE).await;
    let reads = run.reads();
    let of_first = reads.iter().filter(|read| **read == Read::Pull(1)).count();
    assert!((3..=5).contains(&of_first), "{reads:?}");
    assert!(run.published <= of_first, "{}", run.published);
    assert_eq!(run.checks().await, known("pending", 20, 20));

    // A count alone is a change, which a refresh announces once.
    run.published = 0;
    lock(&run.github).runs = BTreeMap::from([("SUCCESS", 20), ("QUEUED", 1)]);
    for _ in 0..2 {
        run.observer.refresh_pr(run.project, 1);
        run.run(MINUTE).await;
        assert_eq!(run.published, 1);
    }
    assert_eq!(run.checks().await, known("pending", 20, 21));
}

#[laravel::test(app = crate::app::testing)]
async fn the_safety_sync_keeps_its_period_under_constant_hints(_app: Application) {
    let mut run = Loop::start().await;
    for _ in 0..31 {
        run.observer
            .hint_pr(REPOSITORY, "client/app", 1, Change::Checks, None);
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
        run.observer
            .hint_pr(REPOSITORY, "client/app", 1, Change::Checks, None);
    }
    lock(&run.github).limit = Some(limited.clone());
    run.run(MINUTE).await;
    assert_eq!(run.reads().last(), Some(&limited));
    assert!(run.paused().await);
    assert_eq!(run.rows().await, 2);

    lock(&run.github).runs = BTreeMap::from([("SUCCESS", 7)]);
    run.observer
        .hint_pr(REPOSITORY, "client/app", 1, Change::Checks, None);
    run.observer
        .hint_pr(REPOSITORY, "client/app", 2, Change::Checks, None);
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
    run.observer
        .hint_pr(REPOSITORY, "Client/App", 99, Change::Checks, None);
    // Another repository the App is installed on belongs to no Project.
    run.observer
        .hint_pr(902, "client/other", 5, Change::Checks, None);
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
    run.observer
        .hint_pr(REPOSITORY, "client/app", 99, Change::Checks, None);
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
    run.observer
        .hint_pr(REPOSITORY, "client/app", 1, Change::Checks, None);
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
    run.observer
        .hint_pr(REPOSITORY, "client/app", 1, Change::Checks, None);
    run.run(MINUTE).await;
    assert_eq!((run.rows().await, run.published), (0, 1));
    assert!(store::list_sources().await.unwrap().is_empty());
}

/// Every event that can change an open pull request wakes its reader within the hint window, and the reader then gets
/// the new values with one read of each view the event can change.
#[laravel::test(app = crate::app::testing)]
async fn unchanged_summary_wakes_open_detail(_app: Application) {
    type Step = (
        &'static str,
        Value,
        fn(&mut GitHub),
        /* the row stays the same */ bool,
        fn(&[Value; 4]) -> bool,
    );
    let pull = |action: &str| json!({"action": action, "pull_request": {"number": 1}});
    let run_of = |action: &str| json!({"action": action, "check_run": {"head_sha": HEAD, "pull_requests": [{"number": 1}]}});
    let comment = json!({"action": "edited", "issue": {"number": 1, "pull_request": {"url": "u"}}});
    let talk: &[Read] = &[Read::Pull(1), Read::Detail(1), Read::Activity(1)];
    let checks: &[Read] = &[Read::Pull(1), Read::Detail(1)];
    let push: &[Read] = &[
        Read::Pull(1),
        Read::Detail(1),
        Read::Activity(1),
        Read::Diff,
    ];
    let steps: Vec<(Step, &[Read])> = vec![
        (
            (
                "issue_comment",
                comment,
                |github| {
                    github.fields["comments"] = json!({"nodes": [{
                        "id": "IC_1", "createdAt": "2026-12-24T10:00:00Z", "body": "Edited",
                    }]});
                },
                true,
                |[_, activity, ..]| activity["comments"][0]["body"] == "Edited",
            ),
            talk,
        ),
        (
            (
                "pull_request_review_thread",
                pull("resolved"),
                |github| {
                    github.fields["reviewThreads"] = json!({"nodes": [{
                        "id": "PRRT_1", "path": "a", "isResolved": true, "comments": {"nodes": [
                            {"id": "PRRC_1", "createdAt": "2026-12-24T10:00:00Z", "body": "Why?"},
                        ]},
                    }]});
                },
                true,
                |[_, activity, ..]| activity["reviewThreads"][0]["isResolved"] == true,
            ),
            talk,
        ),
        (
            (
                "pull_request_review",
                pull("submitted"),
                |github| {
                    let review = json!({"nodes": [{
                        "id": "PRR_1", "state": "COMMENTED", "body": "Looks odd",
                        "submittedAt": "2026-12-24T11:00:00Z", "author": {"__typename": "User", "login": "octo"},
                    }]});
                    github.fields["reviews"] = review.clone();
                    github.fields["latestReviews"] = review;
                },
                true,
                |[detail, activity, ..]| {
                    detail["reviewers"][0]["login"] == "octo"
                        && activity["comments"][1]["body"] == "Looks odd"
                },
            ),
            talk,
        ),
        (
            (
                "check_run",
                run_of("created"),
                |github| github.contexts = json!([check("IN_PROGRESS", json!(null))]),
                true,
                |[detail, ..]| detail["checks"][0]["status"] == "pending",
            ),
            checks,
        ),
        (
            (
                "check_run",
                run_of("completed"),
                |github| github.contexts = json!([check("COMPLETED", json!("FAILURE"))]),
                true,
                |[detail, ..]| detail["checks"][0]["status"] == "failure",
            ),
            checks,
        ),
        (
            (
                "status",
                json!({"sha": HEAD, "state": "success"}),
                |github| {
                    github.contexts = json!([
                        {"__typename": "StatusContext", "context": "deploy", "state": "SUCCESS"},
                    ]);
                },
                true,
                |[detail, ..]| detail["checks"][0]["name"] == "deploy",
            ),
            // Both pull requests have this head.
            &[Read::Pull(1), Read::Pull(2), Read::Detail(1)],
        ),
        (
            (
                "pull_request",
                pull("edited"),
                |github| github.fields["title"] = json!("Basket"),
                false,
                |[detail, ..]| detail["title"] == "Basket",
            ),
            talk,
        ),
        (
            (
                "pull_request",
                pull("labeled"),
                |github| {
                    github.fields["labels"] =
                        json!({"nodes": [{"name": "ready", "color": "00ff00"}]});
                },
                false,
                |[detail, ..]| detail["labels"][0]["name"] == "ready",
            ),
            talk,
        ),
        (
            (
                "pull_request",
                pull("closed"),
                |github| github.fields["state"] = json!("CLOSED"),
                false,
                |[detail, ..]| detail["state"] == "closed",
            ),
            talk,
        ),
        (
            (
                "pull_request",
                pull("reopened"),
                |github| github.fields["state"] = json!("OPEN"),
                false,
                |[detail, ..]| detail["state"] == "open",
            ),
            push,
        ),
        (
            (
                "pull_request",
                pull("synchronize"),
                |github| (github.head, github.diff) = (OTHER_HEAD, "diff --git a/b b/b"),
                false,
                |[detail, _, diff, _]| {
                    detail["headSha"] == OTHER_HEAD && diff["patch"] == "diff --git a/b b/b"
                },
            ),
            push,
        ),
        // The push itself names only the head it left.
        (
            (
                "push",
                json!({"ref": "refs/heads/feat-1", "before": OTHER_HEAD, "after": HEAD}),
                |github| (github.head, github.diff) = (HEAD, "diff --git a/c b/c"),
                false,
                |[detail, _, diff, _]| {
                    detail["headSha"] == HEAD && diff["patch"] == "diff --git a/c b/c"
                },
            ),
            push,
        ),
    ];

    let mut run = Loop::start().await;
    run.run(MINUTE).await;
    for ((event, body, change, same_row, fresh), refills) in steps {
        let step = format!("{event} {body}");
        // Every view is as young as the others, so none expires on its own.
        run.observer.detail_cache().clear();
        assert!(!fresh(&run.open().await), "{step}");
        let row = run.row().await;
        run.reads();
        run.published = 0;

        change(&mut lock(&run.github));
        run.deliver(event, body.clone());
        run.run(Duration::from_secs(2)).await;
        run.deliver(event, body);
        run.run(Duration::from_millis(2_900)).await;
        assert_eq!((run.published, run.reads()), (0, vec![]), "{step}");
        run.run(Duration::from_millis(200)).await;
        assert_eq!(run.published, 1, "{step}");

        assert!(fresh(&run.open().await), "{step}");
        assert_eq!(run.row().await == row, same_row, "{step}");
        // The second delivery shares the first one's window, so nothing is left of the burst.
        run.run(Duration::from_secs(10)).await;
        run.open().await;
        assert_eq!(
            (run.published, run.reads()),
            (1, refills.to_vec()),
            "{step}"
        );
    }

    run.published = 0;
    run.deliver(
        "issue_comment",
        json!({"action": "created", "issue": {"number": 1}}),
    );
    run.deliver(
        "push",
        json!({"ref": "refs/heads/feat-1", "before": "c".repeat(40), "after": "d".repeat(40)}),
    );
    run.deliver("status", json!({"sha": "c".repeat(40)}));
    run.deliver("release", json!({"action": "published"}));
    run.run(Duration::from_secs(10)).await;
    run.open().await;
    assert_eq!((run.published, run.reads()), (0, vec![]));
}

/// A diff read before a push and answered after it reaches only the reader that asked before the push.
#[laravel::test(app = crate::app::testing)]
async fn stale_fill_cannot_undo_invalidation(_app: Application) {
    let mut run = Loop::start().await;
    run.run(MINUTE).await;
    let (answer, answered) = tokio::sync::oneshot::channel::<Value>();
    let (cache, project) = (run.observer.detail_cache().clone(), run.project);
    let view = View::Diff {
        commit: None,
        page: 1,
    };
    let old = tokio::spawn(async move {
        cache
            .read(project, 1, view, async || Ok(answered.await.unwrap()))
            .await
    });
    tokio::task::yield_now().await;

    lock(&run.github).head = OTHER_HEAD;
    lock(&run.github).diff = "diff --git a/b b/b";
    run.deliver(
        "pull_request",
        json!({"action": "synchronize", "pull_request": {"number": 1}}),
    );
    run.run(Duration::from_secs(6)).await;
    run.reads();
    assert_eq!(run.diff(None).await["patch"], "diff --git a/b b/b");

    answer.send(json!({"patch": "old"})).unwrap();
    assert_eq!(old.await.unwrap().unwrap()["patch"], "old");
    assert_eq!(run.diff(None).await["patch"], "diff --git a/b b/b");
    assert_eq!(run.reads(), [Read::Diff]);
}

/// More hinted pull requests than single reads are worth turn into one full sync, which still evicts by hint.
#[laravel::test(app = crate::app::testing)]
async fn a_check_storm_over_many_pull_requests_keeps_the_diff_warm(_app: Application) {
    let mut run = Loop::start().await;
    run.run(MINUTE).await;
    run.open().await;
    run.reads();
    run.published = 0;
    lock(&run.github).runs = BTreeMap::from([("SUCCESS", 7)]);
    for number in 1..=21 {
        run.observer
            .hint_pr(REPOSITORY, "client/app", number, Change::Checks, None);
    }
    run.run(Duration::from_secs(6)).await;
    assert_eq!(run.published, 1);
    assert_eq!(run.reads()[..2], [Read::Open, Read::Closed]);
    run.open().await;
    assert_eq!(run.reads(), [Read::Detail(1)]);
}

/// A sync that finds a new head without any hint still evicts the diff before it announces the change.
#[laravel::test(app = crate::app::testing)]
async fn a_push_whose_webhook_was_lost_evicts_every_view(_app: Application) {
    let mut run = Loop::start().await;
    run.run(MINUTE).await;
    run.run(PERIOD - MINUTE - Duration::from_secs(10)).await;
    run.open().await;
    run.published = 0;
    lock(&run.github).head = OTHER_HEAD;
    lock(&run.github).diff = "diff --git a/b b/b";
    run.run(Duration::from_secs(15)).await;
    assert_eq!(run.published, 1);
    let [detail, _, diff, _] = run.open().await;
    assert_eq!(detail["headSha"], OTHER_HEAD);
    assert_eq!(diff["patch"], "diff --git a/b b/b");
}

/// A pause keeps what each hint reported, and a reader that the limit refused hears when it ends.
#[laravel::test(app = crate::app::testing)]
async fn a_pause_holds_the_notice_and_a_refused_reader_hears_of_its_end(_app: Application) {
    let mut run = Loop::start().await;
    run.run(MINUTE).await;
    run.open().await;
    run.published = 0;
    lock(&run.github).limit = Some(Read::Pull(1));
    lock(&run.github).diff = "diff --git a/b b/b";
    let pushed = json!({"action": "synchronize", "pull_request": {"number": 1}});
    run.deliver("pull_request", pushed);
    run.run(MINUTE).await;
    run.deliver("status", json!({"sha": HEAD}));
    run.run(2 * MINUTE).await;
    assert_eq!(run.published, 0);
    run.run(3 * MINUTE).await;
    assert_eq!(run.published, 1);
    assert_eq!(run.diff(None).await["patch"], "diff --git a/b b/b");

    run.published = 0;
    lock(&run.github).limit = Some(Read::Detail(1));
    let limited = run.detail().await;
    assert!(matches!(limited, Err(PrReadError::RateLimited(Some(_)))));
    let retry_at = (run.observer.clock)() + TimeDelta::minutes(5);
    run.observer.wake_readers(Some(retry_at));
    run.run(4 * MINUTE).await;
    assert_eq!(run.published, 0);
    run.run(2 * MINUTE).await;
    assert_eq!(run.published, 1);
    run.detail().await.unwrap();
}

/// A safety sync that is due at the same moment does not delay a hinted pull request.
#[laravel::test(app = crate::app::testing)]
async fn hinted_work_goes_before_a_safety_sync(_app: Application) {
    let mut run = Loop::start().await;
    run.run(MINUTE).await;
    run.reads();
    run.published = 0;
    run.deliver("status", json!({"sha": HEAD}));
    tokio::time::pause();
    tokio::time::advance(PERIOD).await;
    tokio::time::resume();
    run.run(Duration::from_secs(1)).await;
    let expected = [Read::Pull(1), Read::Pull(2), Read::Open, Read::Closed];
    assert_eq!((run.published, run.reads()), (1, expected.to_vec()));
}

/// The event of a pull request whose head is now `OTHER_HEAD`.
fn synchronize(number: i64) -> Value {
    let pull = json!({"number": number, "head": {"sha": OTHER_HEAD}});
    json!({"action": "synchronize", "pull_request": pull})
}

/// CI starts on a new head before the Hub has read that head. The read that finds it answers both events.
#[laravel::test(app = crate::app::testing)]
async fn a_push_and_the_checks_of_its_new_head_share_one_read(_app: Application) {
    let mut run = Loop::start().await;
    run.run(MINUTE).await;
    run.open().await;
    run.reads();
    run.published = 0;

    lock(&run.github).heads = BTreeMap::from([(1, OTHER_HEAD)]);
    run.deliver("pull_request", synchronize(1));
    run.run(Duration::from_secs(2)).await;
    run.deliver("status", json!({"sha": OTHER_HEAD}));
    let reads = run.follow(Duration::from_secs(15)).await;
    assert_eq!(reads, [Read::Pull(1), Read::Detail(1)]);
    assert_eq!(run.published, 1);
    assert_eq!(run.detail().await.unwrap()["headSha"], OTHER_HEAD);
    assert!(run.observer.hinted().is_empty());

    // An event that arrives while GitHub answers gets a read of its own.
    run.open().await;
    run.reads();
    run.published = 0;
    let observer = Arc::clone(&run.observer);
    let late = move || observer.hint_head(REPOSITORY, OTHER_HEAD);
    lock(&run.github).during = Some((Read::Pull(1), Box::new(late)));
    run.deliver("pull_request", synchronize(1));
    let reads = run.follow(Duration::from_secs(15)).await;
    let twice = [
        Read::Pull(1),
        Read::Detail(1),
        Read::Pull(1),
        Read::Detail(1),
    ];
    assert_eq!(reads, twice);
    assert_eq!(run.published, 2);
}

/// A younger commit event that another pull request shares is answered for each of them once.
#[laravel::test(app = crate::app::testing)]
async fn a_shared_head_refreshes_each_of_its_pull_requests_once(_app: Application) {
    let mut run = Loop::start().await;
    lock(&run.github).heads = BTreeMap::from([(2, OTHER_HEAD)]);
    run.run(MINUTE).await;
    let once = [Read::Pull(1), Read::Detail(1), Read::Pull(2)];

    // #1 moves to the head #2 already has.
    run.detail().await.unwrap();
    run.reads();
    lock(&run.github).head = OTHER_HEAD;
    run.deliver("pull_request", synchronize(1));
    run.run(Duration::from_secs(2)).await;
    run.deliver("status", json!({"sha": OTHER_HEAD}));
    assert_eq!(run.follow(Duration::from_secs(15)).await, once);

    // Both have it, and the older event names #1 by its number.
    let check = json!({"action": "completed", "check_run": {"pull_requests": [{"number": 1}]}});
    run.deliver("check_run", check);
    run.run(Duration::from_secs(2)).await;
    run.deliver("status", json!({"sha": OTHER_HEAD}));
    assert_eq!(run.follow(Duration::from_secs(15)).await, once);
}

/// Two branches at one commit, as in stacked work: a push moves only its own.
#[laravel::test(app = crate::app::testing)]
async fn a_push_refreshes_only_the_pull_requests_of_its_branch(_app: Application) {
    let mut run = Loop::start().await;
    run.run(MINUTE).await;
    run.open().await;
    run.reads();
    run.published = 0;
    let push = |name: &str| json!({"ref": name, "before": HEAD, "after": OTHER_HEAD});

    // Another branch and a tag at that commit concern no pull request.
    run.deliver("push", push("refs/heads/release"));
    run.deliver("push", push("refs/tags/feat-1"));
    run.run(Duration::from_secs(10)).await;
    run.open().await;
    assert_eq!((run.published, run.reads()), (0, vec![]));

    // The branch of #2 leaves #1 as warm as it was.
    lock(&run.github).heads = BTreeMap::from([(2, OTHER_HEAD)]);
    run.deliver("push", push("refs/heads/feat-2"));
    run.run(Duration::from_secs(10)).await;
    run.open().await;
    assert_eq!((run.published, run.reads()), (1, vec![Read::Pull(2)]));

    // The branch of #1 has everything of #1 read again.
    lock(&run.github).head = OTHER_HEAD;
    run.deliver("push", push("refs/heads/feat-1"));
    run.run(Duration::from_secs(10)).await;
    run.open().await;
    let all = vec![
        Read::Pull(1),
        Read::Detail(1),
        Read::Activity(1),
        Read::Diff,
    ];
    assert_eq!((run.published, run.reads()), (2, all));

    // Checks belong to the commit, whichever branch it is on.
    run.deliver("status", json!({"sha": OTHER_HEAD}));
    run.run(Duration::from_secs(10)).await;
    assert_eq!(run.reads(), [Read::Pull(1), Read::Pull(2)]);
}

/// The end of a limit that refused a reader is announced at its own time, whatever else the Project does meanwhile.
#[laravel::test(app = crate::app::testing)]
async fn other_work_never_consumes_a_readers_retry(_app: Application) {
    let mut run = Loop::start().await;
    run.run(MINUTE).await;
    run.detail().await.unwrap();
    run.reads();
    run.published = 0;
    let now = (run.observer.clock)();
    let first = Some(now + TimeDelta::minutes(5));
    let second = Some(now + TimeDelta::minutes(7));
    // One reader asks twice within its limit, and another has a later one.
    run.observer.wake_readers(first);
    run.observer.wake_readers(first);
    run.observer.wake_readers(second);

    run.observer.refresh_pr(run.project, 2);
    run.run(Duration::from_secs(1)).await;
    run.detail().await.unwrap();
    assert_eq!((run.published, run.reads()), (0, vec![Read::Pull(2)]));
    run.observer.refresh_project(run.project);
    run.run(Duration::from_secs(4 * 60 + 58)).await;
    assert_eq!(
        (run.published, run.reads()),
        (0, vec![Read::Open, Read::Closed])
    );
    run.run(Duration::from_secs(3)).await;
    assert_eq!((run.published, run.reads()), (1, vec![]));
    run.run(MINUTE).await;
    assert_eq!(run.published, 1);
    run.run(MINUTE).await;
    assert_eq!((run.published, run.reads()), (2, vec![]));
}

/// A summary that fails still answers every event that was there before it, so the burst stays one refill.
#[laravel::test(app = crate::app::testing)]
async fn a_failed_summary_answers_the_whole_burst(_app: Application) {
    let mut run = Loop::start().await;
    lock(&run.github).heads = BTreeMap::from([(2, OTHER_HEAD)]);
    run.run(MINUTE).await;
    let status = || ("status", json!({"sha": HEAD}));
    let check = || {
        let run = json!({"head_sha": HEAD, "pull_requests": [{"number": 1}]});
        (
            "check_run",
            json!({"action": "completed", "check_run": run}),
        )
    };
    let push = json!({"ref": "refs/heads/feat-1", "before": HEAD, "after": OTHER_HEAD});
    let [detail, activity, diff] = [Read::Detail(1), Read::Activity(1), Read::Diff];
    for (older, younger, refilled) in [
        (status(), check(), vec![]),
        (check(), status(), vec![]),
        // The widest change of the burst decides what is read again.
        (check(), ("push", push), vec![activity, diff]),
    ] {
        let burst = format!("{} then {}", older.0, younger.0);
        run.observer.detail_cache().clear();
        run.open().await;
        run.reads();
        run.published = 0;
        let moved = younger.0 == "push";
        if moved {
            lock(&run.github).heads.insert(1, OTHER_HEAD);
        }
        lock(&run.github).dropped = Some(Read::Pull(1));
        run.deliver(older.0, older.1);
        run.run(Duration::from_secs(3)).await;
        run.deliver(younger.0, younger.1);
        let reads = run.follow(Duration::from_secs(15)).await;
        // The second summary only repairs the row.
        let expected = [Read::Pull(1), detail.clone(), Read::Pull(1)];
        assert_eq!(reads, expected, "{burst}");
        // The list hears of the new head once the row has it.
        assert_eq!(run.published, 1 + usize::from(moved), "{burst}");
        assert!(run.observer.hinted().is_empty(), "{burst}");
        run.open().await;
        assert_eq!(run.reads(), refilled, "{burst}");
    }

    // A report that arrives while the failing read is under way still gets the next one.
    run.published = 0;
    let observer = Arc::clone(&run.observer);
    let late = move || observer.hint_pr(REPOSITORY, "client/app", 1, Change::Checks, None);
    lock(&run.github).during = Some((Read::Pull(1), Box::new(late)));
    lock(&run.github).dropped = Some(Read::Pull(1));
    let (event, body) = check();
    run.deliver(event, body);
    let reads = run.follow(Duration::from_secs(15)).await;
    let twice = [Read::Pull(1), detail.clone(), Read::Pull(1), detail];
    assert_eq!((run.published, reads), (2, twice.to_vec()));
}

/// A failed summary leaves the row at the old head. It is read again, so a later status of the new head finds its reader.
#[laravel::test(app = crate::app::testing)]
async fn a_failed_summary_of_a_push_still_learns_its_head(_app: Application) {
    let mut run = Loop::start().await;
    run.run(MINUTE).await;
    run.open().await;
    run.reads();
    run.published = 0;

    lock(&run.github).heads = BTreeMap::from([(1, OTHER_HEAD)]);
    lock(&run.github).contexts = json!([check("IN_PROGRESS", json!(null))]);
    lock(&run.github).dropped = Some(Read::Pull(1));
    let push = json!({"ref": "refs/heads/feat-1", "before": HEAD, "after": OTHER_HEAD});
    run.deliver("push", push);
    run.run(Duration::from_secs(2)).await;
    run.deliver("pull_request", synchronize(1));
    let reads = run.follow(Duration::from_secs(13)).await;
    assert_eq!(reads, [Read::Pull(1), Read::Detail(1), Read::Pull(1)]);
    // The second notice tells the list of the new head. The views stay warm.
    assert_eq!(run.published, 2);
    assert_eq!(run.row().await["headSha"], OTHER_HEAD);
    assert_eq!(
        run.detail().await.unwrap()["checks"][0]["status"],
        "pending"
    );
    assert!(run.observer.hinted().is_empty());

    lock(&run.github).contexts = json!([check("COMPLETED", json!("SUCCESS"))]);
    run.deliver("status", json!({"sha": OTHER_HEAD}));
    run.run(Duration::from_millis(5_100)).await;
    assert_eq!((run.published, run.reads()), (3, vec![Read::Pull(1)]));
    assert_eq!(
        run.detail().await.unwrap()["checks"][0]["status"],
        "success"
    );
}

/// While nobody knows the head of a pull request, a status of it reaches its reader with the read that finds the head:
/// also when another pull request has that commit, and through more than one failure.
#[laravel::test(app = crate::app::testing)]
async fn a_status_waits_for_a_head_that_no_read_has_found(_app: Application) {
    let mut run = Loop::start().await;
    lock(&run.github).heads = BTreeMap::from([(2, OTHER_HEAD)]);
    run.run(MINUTE).await;
    run.detail().await.unwrap();
    run.reads();
    run.published = 0;

    lock(&run.github).head = OTHER_HEAD;
    lock(&run.github).dropped = Some(Read::Pull(1));
    // No webhook names the new head.
    let comment = json!({"action": "edited", "issue": {"number": 1, "pull_request": {"url": "u"}}});
    run.deliver("issue_comment", comment);
    run.run(Duration::from_secs(2)).await;
    // Already there when the first read begins, so its notice serves #1. #2 gets its own read.
    run.deliver("status", json!({"sha": OTHER_HEAD}));
    let reads = run.follow(Duration::from_secs(6)).await;
    assert_eq!(reads, [Read::Pull(1), Read::Detail(1), Read::Pull(2)]);

    // This one comes later, and the next read of #1, at ten seconds, fails too. The third one finds the head.
    lock(&run.github).dropped = Some(Read::Pull(1));
    run.deliver("status", json!({"sha": OTHER_HEAD}));
    let reads = run.follow(Duration::from_secs(5)).await;
    assert_eq!(reads, [Read::Pull(1), Read::Pull(2)]);
    let reads = run.follow(Duration::from_secs(15)).await;
    assert_eq!(reads, [Read::Pull(1), Read::Detail(1)]);
    assert_eq!(run.detail().await.unwrap()["headSha"], OTHER_HEAD);
    assert!(run.observer.hinted().is_empty());

    // With every head known again, a commit of no pull request is forgotten.
    run.deliver("status", json!({"sha": "c".repeat(40)}));
    assert_eq!(run.follow(Duration::from_secs(10)).await, []);
    assert!(run.observer.hinted().is_empty());
}

/// Retries thin out and end, and the safety sync takes over.
#[laravel::test(app = crate::app::testing)]
async fn an_unreadable_summary_is_retried_ever_less(_app: Application) {
    let mut run = Loop::start().await;
    run.run(MINUTE).await;
    run.reads();
    run.published = 0;
    lock(&run.github).refuse = Some((503, "Service unavailable"));
    run.deliver("pull_request", synchronize(1));
    run.run(8 * MINUTE).await;
    // At 5, 10, 20, 40, 80, 160 and 320 seconds.
    assert_eq!(run.reads(), vec![Read::Pull(1); 7]);
    assert_eq!(run.published, 1);
    lock(&run.github).refuse = None;
    run.run(2 * MINUTE).await;
    assert_eq!(run.reads(), [Read::Open, Read::Closed]);
    run.run(2 * PERIOD).await;
    assert!(!run.reads().contains(&Read::Pull(1)));
}

/// The retries of one pull request never hold back a commit of another: each report of it opens its own window.
#[laravel::test(app = crate::app::testing)]
async fn retries_of_one_pull_request_never_delay_another(_app: Application) {
    let mut run = Loop::start().await;
    lock(&run.github).heads = BTreeMap::from([(2, OTHER_HEAD)]);
    run.run(MINUTE).await;
    run.reads();
    let millis = Duration::from_millis;

    // GitHub is down for the reads of #2 at 5, 10, 20 and 40 seconds.
    lock(&run.github).refuse = Some((503, "Service unavailable"));
    let comment = json!({"action": "edited", "issue": {"number": 2, "pull_request": {"url": "u"}}});
    run.deliver("issue_comment", comment);
    run.run(millis(41_000)).await;
    assert_eq!(run.reads(), vec![Read::Pull(2); 4]);
    lock(&run.github).refuse = None;
    run.detail().await.unwrap();
    run.reads();
    run.published = 0;

    // Two statuses of #1, at 41 and at 50 seconds.
    for (notices, context, expected, rest) in [
        (1, check("IN_PROGRESS", json!(null)), "pending", 3_900),
        (2, check("COMPLETED", json!("SUCCESS")), "success", 24_400),
    ] {
        lock(&run.github).contexts = json!([context]);
        run.deliver("status", json!({"sha": HEAD}));
        run.run(millis(5_100)).await;
        assert_eq!((run.published, run.reads()), (notices, vec![Read::Pull(1)]));
        let detail = run.detail().await.unwrap();
        assert_eq!(detail["checks"][0]["status"], expected);
        assert_eq!(run.reads(), [Read::Detail(1)]);
        run.run(millis(rest)).await;
        assert_eq!((run.published, run.reads()), (notices, vec![]));
    }

    // #2 keeps its own time, 80 seconds, and no commit waits after it.
    run.run(millis(1_000)).await;
    assert_eq!(run.reads(), [Read::Pull(2)]);
    assert!(run.observer.hinted().is_empty());
}

/// A retry that finds a head nobody announced evicts what readers saw at the old one, even when the change that was
/// announced was as wide. A retry that finds the announced head only repairs the row.
#[laravel::test(app = crate::app::testing)]
async fn a_retry_never_hides_a_later_push(_app: Application) {
    let mut run = Loop::start().await;
    run.run(MINUTE).await;
    let every = [Read::Detail(1), Read::Activity(1), Read::Diff];
    let once = [vec![Read::Pull(1)], every.to_vec()].concat();
    let retarget = |run: &Loop, base: &str, head: &str| {
        lock(&run.github).fields["baseRefName"] = json!(base);
        lock(&run.github).dropped = Some(Read::Pull(1));
        let pull = json!({"number": 1, "head": {"sha": head}});
        let changes = json!({"base": {"ref": {"from": "main"}}});
        let body = json!({"action": "edited", "pull_request": pull, "changes": changes});
        run.deliver("pull_request", body);
    };
    let push = |before: &str, after: &str| json!({"ref": "refs/heads/feat-1", "before": before, "after": after});
    let seconds = Duration::from_secs;

    // The repair alone: one refill, and the list hears of the new base.
    run.warm().await;
    retarget(&run, "next", HEAD);
    let reads = run.watch(seconds(20), true).await;
    assert_eq!(reads, [once.clone(), vec![Read::Pull(1)]].concat());
    assert_eq!(run.published, 2);

    // A push between the first notice, at five seconds, and the retry, at ten.
    run.warm().await;
    retarget(&run, "main", HEAD);
    assert_eq!(run.watch(seconds(7), true).await, once);
    lock(&run.github).heads.insert(1, OTHER_HEAD);
    lock(&run.github).diff = "diff --git a/b b/b";
    run.deliver("push", push(HEAD, OTHER_HEAD));
    assert_eq!(run.watch(Duration::from_millis(5_250), true).await, once);
    let [detail, _, diff, _] = run.open().await;
    assert_eq!(detail["headSha"], OTHER_HEAD);
    assert_eq!(diff["patch"], "diff --git a/b b/b");
    assert_eq!(run.watch(seconds(15), true).await, []);
    assert_eq!(run.published, 2);

    // The retry finds the push before its webhook arrives.
    run.warm().await;
    retarget(&run, "next", OTHER_HEAD);
    assert_eq!(run.watch(seconds(7), true).await, once);
    lock(&run.github).heads.insert(1, HEAD);
    lock(&run.github).diff = "diff --git a/c b/c";
    assert_eq!(run.watch(seconds(4), true).await, once);
    run.deliver("push", push(OTHER_HEAD, HEAD));
    assert_eq!(run.watch(seconds(15), true).await, []);
    let [detail, _, diff, _] = run.open().await;
    assert_eq!(detail["headSha"], HEAD);
    assert_eq!(diff["patch"], "diff --git a/c b/c");

    // The branch moves away and back, so the row never changes, but a reader saw the head in between.
    run.warm().await;
    lock(&run.github).heads.insert(1, OTHER_HEAD);
    lock(&run.github).dropped = Some(Read::Pull(1));
    run.deliver("push", push(HEAD, OTHER_HEAD));
    assert_eq!(run.watch(seconds(7), true).await, once);
    lock(&run.github).heads.insert(1, HEAD);
    run.deliver("push", push(OTHER_HEAD, HEAD));
    assert_eq!(run.watch(seconds(15), true).await, once);
    assert_eq!(run.detail().await.unwrap()["headSha"], HEAD);
    assert_eq!(run.published, 2);
}

/// A webhook gave #1 the head `OTHER_HEAD`, and GitHub was down for every read of it since. At 42 seconds, two after the
/// last retry and with GitHub back, `event` is delivered while #1 is at `head`. It has `refilled` read again within its
/// own window, or it is about another branch and leaves #1 to the retry at 80 seconds.
async fn after_an_outage(event: &str, body: Value, head: &'static str, refilled: &[Read]) {
    let millis = Duration::from_millis;
    let mut run = Loop::start().await;
    run.run(MINUTE).await;
    run.reads();
    lock(&run.github).heads = BTreeMap::from([(1, OTHER_HEAD)]);
    lock(&run.github).contexts = json!([check("IN_PROGRESS", json!(null))]);
    lock(&run.github).refuse = Some((503, "Service unavailable"));
    run.deliver("pull_request", synchronize(1));
    run.run(millis(41_000)).await;
    assert_eq!(run.reads(), vec![Read::Pull(1); 4]);
    lock(&run.github).refuse = None;
    run.warm().await;
    run.run(millis(1_000)).await;

    lock(&run.github).heads.insert(1, head);
    lock(&run.github).contexts = json!([check("COMPLETED", json!("SUCCESS"))]);
    lock(&run.github).diff = "diff --git a/b b/b";
    run.deliver(event, body);
    run.run(millis(5_100)).await;
    let read = usize::from(!refilled.is_empty());
    assert_eq!(run.published, read);
    assert_eq!(run.reads(), vec![Read::Pull(1); read]);
    let [detail, _, diff, _] = run.open().await;
    assert_eq!(run.reads(), refilled);
    if read == 1 {
        assert_eq!(detail["headSha"], head);
        assert_eq!(detail["checks"][0]["status"], "success");
        assert_eq!(run.row().await["headSha"], head);
    }
    if refilled.contains(&Read::Diff) {
        assert_eq!(diff["patch"], "diff --git a/b b/b");
    }

    // The read that answered the event was also the one the retry was for.
    run.run(millis(31_000)).await;
    assert_eq!(run.reads(), []);
    run.run(millis(4_000)).await;
    assert_eq!(run.reads(), vec![Read::Pull(1); 1 - read]);
    assert!(run.observer.hinted().is_empty());
}

fn push_to(branch: &str) -> Value {
    json!({"ref": format!("refs/heads/{branch}"), "before": OTHER_HEAD, "after": THIRD_HEAD})
}

#[laravel::test(app = crate::app::testing)]
async fn a_status_finds_an_unread_pull_request_by_its_announced_head(_app: Application) {
    let status = json!({"sha": OTHER_HEAD});
    after_an_outage("status", status, OTHER_HEAD, &[Read::Detail(1)]).await;
}

#[laravel::test(app = crate::app::testing)]
async fn a_push_finds_an_unread_pull_request_by_its_announced_head(_app: Application) {
    let every = [Read::Detail(1), Read::Activity(1), Read::Diff];
    after_an_outage("push", push_to("feat-1"), THIRD_HEAD, &every).await;
}

#[laravel::test(app = crate::app::testing)]
async fn a_push_of_another_branch_leaves_an_unread_pull_request_to_its_retry(_app: Application) {
    after_an_outage("push", push_to("feat-9"), OTHER_HEAD, &[]).await;
}

/// Events that were all there before the read that failed are one burst, also when only one of them names #1 and the
/// others are about the heads it moved through.
#[laravel::test(app = crate::app::testing)]
async fn a_failed_summary_answers_events_of_the_heads_it_was_told(_app: Application) {
    let mut run = Loop::start().await;
    run.run(MINUTE).await;
    run.warm().await;
    lock(&run.github).heads = BTreeMap::from([(1, THIRD_HEAD)]);
    lock(&run.github).dropped = Some(Read::Pull(1));
    run.deliver("pull_request", synchronize(1));
    run.run(Duration::from_secs(1)).await;
    run.deliver("status", json!({"sha": OTHER_HEAD}));
    run.deliver("push", push_to("feat-1"));
    run.run(Duration::from_secs(1)).await;
    run.deliver("status", json!({"sha": THIRD_HEAD}));
    let reads = run.watch(Duration::from_secs(20), true).await;
    let once = [
        Read::Pull(1),
        Read::Detail(1),
        Read::Activity(1),
        Read::Diff,
        Read::Pull(1),
    ];
    assert_eq!(reads, once);
    assert_eq!(run.published, 2);
    assert_eq!(run.row().await["headSha"], THIRD_HEAD);
    assert!(run.observer.hinted().is_empty());
}

/// The merge queue facts of `number` in the list: whether it is queued, and where.
async fn place(number: i64) -> (Option<bool>, Option<i64>) {
    let entry = store::find_by_repository_and_number("client/app", number);
    let entry = entry.await.unwrap().unwrap();
    (entry.is_in_merge_queue, entry.merge_queue_position)
}

fn at(position: i64) -> (Option<bool>, Option<i64>) {
    (Some(true), Some(position))
}

const OUT: (Option<bool>, Option<i64>) = (Some(false), None);

/// GitHub's event about the place of a pull request in the merge queue of `base`.
fn queue_event(action: &str, number: i64, base: &str) -> Value {
    json!({"action": action, "pull_request": {"number": number, "base": {"ref": base}}})
}

fn group_event(action: &str, number: i64) -> Value {
    json!({"action": action, "merge_group": {
        "base_ref": "refs/heads/main",
        "head_ref": format!("refs/heads/gh-readonly-queue/main/pr-{number}-{HEAD}"),
    }})
}

/// #1 to #4 on `main` and #5 on `release`, each queue as `positions` says, synced and with nothing counted yet.
async fn lined_up(positions: &[(i64, i64)]) -> Loop {
    let mut run = Loop::start().await;
    {
        let mut github = lock(&run.github);
        for number in 1..=4 {
            github.each.insert(number, json!({"baseRefName": "main"}));
        }
        github.each.insert(5, json!({"baseRefName": "release"}));
        github.line_up(positions);
    }
    run.run(MINUTE).await;
    run.warm().await;
    run
}

/// Whoever enters or leaves a merge queue moves the others in it, and no event names those. One read of the open list
/// finds their new positions, evicts their detail and tells the clients.
#[laravel::test(app = crate::app::testing)]
async fn queue_peers_move_on_exit(_app: Application) {
    let window = Duration::from_secs(6);
    // #2 is first, #1 behind it. The views of #1 are open.
    let mut run = lined_up(&[(2, 1), (1, 2), (5, 1)]).await;
    assert_eq!((place(1).await, place(2).await), (at(2), at(1)));
    let position = async |run: &Loop| run.detail().await.unwrap()["mergeQueuePosition"].clone();
    assert_eq!(position(&run).await, 2);

    // #3 enters behind them: nobody moves, and #1 keeps its cached detail.
    lock(&run.github).line_up(&[(2, 1), (1, 2), (3, 3), (5, 1)]);
    run.deliver("pull_request", queue_event("enqueued", 3, "main"));
    run.run(window).await;
    assert_eq!((run.published, run.reads()), (1, vec![Read::Open]));
    assert_eq!((place(3).await, position(&run).await), (at(3), json!(2)));
    assert_eq!(run.reads(), []);

    // #3 jumps the queue. Only its position differs in the row of #1.
    let before = run.row().await;
    lock(&run.github).line_up(&[(3, 1), (2, 2), (1, 3), (5, 1)]);
    run.deliver("pull_request", queue_event("enqueued", 3, "main"));
    run.run(window).await;
    assert_eq!((run.published, run.reads()), (2, vec![Read::Open]));
    let mut row = run.row().await;
    assert_eq!(row["mergeQueuePosition"], 3);
    row["mergeQueuePosition"] = json!(2);
    assert_eq!(row, before);
    assert_eq!(position(&run).await, 3);
    // The position shows in no other view.
    run.open().await;
    assert_eq!(run.reads(), [Read::Detail(1)]);

    // #2 leaves by hand, and #3 because its checks failed.
    for (number, reason, line, expected) in [
        (2, "MANUAL", vec![(3, 1), (1, 2), (5, 1)], 2),
        (3, "CI_FAILURE", vec![(1, 1), (5, 1)], 1),
    ] {
        run.published = 0;
        lock(&run.github).line_up(&line);
        let mut left = queue_event("dequeued", number, "main");
        left["reason"] = json!(reason);
        run.deliver("merge_group", group_event("destroyed", number));
        run.deliver("pull_request", left);
        run.run(window).await;
        assert_eq!(
            (run.published, run.reads()),
            (1, vec![Read::Open]),
            "{reason}"
        );
        assert_eq!(place(number).await, OUT, "{reason}");
        assert_eq!(place(1).await, at(expected), "{reason}");
        assert_eq!(position(&run).await, expected, "{reason}");
        run.reads();
    }
    // The queue of the other branch never moved.
    assert_eq!(place(5).await, at(1));
}

/// A merged or closed pull request is in no list of open ones, so it is read on its own, and its peers from the list.
#[laravel::test(app = crate::app::testing)]
async fn an_ended_pull_request_leaves_the_queue_and_moves_its_peers(_app: Application) {
    let mut run = lined_up(&[(3, 1), (2, 2), (1, 3)]).await;
    for (number, ended, line, expected) in [
        (3, "MERGED", vec![(2, 1), (1, 2)], 2),
        (2, "CLOSED", vec![(1, 1)], 1),
    ] {
        lock(&run.github).line_up(&line);
        lock(&run.github).each.get_mut(&number).unwrap()["state"] = json!(ended);
        run.deliver("pull_request", queue_event("closed", number, "main"));
        run.run(Duration::from_secs(6)).await;
        let reads = [Read::Open, Read::Pull(number)];
        assert_eq!((run.published, run.reads()), (1, reads.to_vec()), "{ended}");
        assert_eq!((place(number).await, place(1).await), (OUT, at(expected)));
        run.published = 0;
    }

    // A peer whose own event was lost is read on its own too, not guessed away.
    lock(&run.github).each.get_mut(&1).unwrap()["state"] = json!("MERGED");
    lock(&run.github).line_up(&[(4, 1)]);
    run.deliver("pull_request", queue_event("enqueued", 4, "main"));
    run.run(Duration::from_secs(6)).await;
    assert_eq!(run.reads(), [Read::Open, Read::Pull(1)]);
    assert_eq!((place(1).await, place(4).await), (OUT, at(1)));
}

/// Deliveries only say that something may have moved. What GitHub answers decides, so a rebuilt group, a repeated event and
/// one from before a re-entry change nothing.
#[laravel::test(app = crate::app::testing)]
async fn queue_events_never_decide_a_position(_app: Application) {
    let window = Duration::from_secs(6);
    let mut run = lined_up(&[(2, 1), (1, 2), (5, 1)]).await;

    // GitHub destroys and rebuilds the groups while everyone stays.
    run.deliver("merge_group", group_event("destroyed", 1));
    run.deliver("merge_group", group_event("destroyed", 2));
    run.deliver("merge_group", group_event("checks_requested", 1));
    run.run(window).await;
    assert_eq!((run.published, run.reads()), (0, vec![Read::Open]));
    assert_eq!((place(1).await, place(2).await), (at(2), at(1)));

    // #2 left and is back, now behind #1. Its exit arrives late and twice.
    lock(&run.github).line_up(&[(1, 1), (2, 2), (5, 1)]);
    run.deliver("pull_request", queue_event("enqueued", 2, "main"));
    run.run(window).await;
    for _ in 0..2 {
        run.deliver("pull_request", queue_event("dequeued", 2, "main"));
        run.run(window).await;
        assert_eq!((place(1).await, place(2).await), (at(1), at(2)));
    }
    assert_eq!(run.reads(), vec![Read::Open; 3]);

    // An event of another branch reads nothing of this one, and one of a branch where nobody waits reads only its own.
    run.published = 0;
    run.open().await;
    run.reads();
    lock(&run.github).line_up(&[(1, 1), (2, 2)]);
    run.deliver("pull_request", queue_event("dequeued", 5, "release"));
    run.run(window).await;
    assert_eq!((run.published, run.reads()), (1, vec![Read::Pull(5)]));
    assert_eq!(place(5).await, OUT);
    run.open().await;
    assert_eq!(run.reads(), []);
}

/// Why the list says that merge queue facts are missing or old.
async fn notice() -> Option<String> {
    store::sync_summary().await.unwrap().notice
}

/// A queue that GitHub could not tell keeps its last known places, says so, and is read again.
#[laravel::test(app = crate::app::testing)]
async fn an_unreadable_queue_keeps_its_places_until_it_is_read(_app: Application) {
    let window = Duration::from_secs(6);
    let dequeued = || queue_event("dequeued", 2, "main");

    // A rate limit holds the queue's read back with the rest of the work.
    let mut run = lined_up(&[(2, 1), (1, 2)]).await;
    lock(&run.github).line_up(&[(1, 1)]);
    lock(&run.github).limit = Some(Read::Open);
    run.deliver("pull_request", dequeued());
    run.run(MINUTE).await;
    assert_eq!(run.reads(), [Read::Open]);
    assert!(run.paused().await);
    assert_eq!((place(1).await, place(2).await), (at(2), at(1)));
    run.run(5 * MINUTE).await;
    assert_eq!((run.published, run.reads()), (1, vec![Read::Open]));
    assert_eq!((place(1).await, place(2).await), (at(1), OUT));
    assert_eq!(run.detail().await.unwrap()["mergeQueuePosition"], 1);

    // The entry of the peer fails: only the one that left is known to have left.
    lock(&run.github).line_up(&[(2, 1), (1, 2)]);
    run.observer.refresh_project(run.project);
    run.run(Duration::from_secs(1)).await;
    run.warm().await;
    lock(&run.github).line_up(&[(1, 1)]);
    lock(&run.github).withheld = Some(1);
    run.deliver("pull_request", dequeued());
    run.run(window).await;
    assert_eq!(run.reads(), [Read::Open]);
    assert_eq!((place(1).await, place(2).await), (at(2), OUT));
    let reason = notice().await.unwrap();
    assert!(
        reason.contains("client/app") && reason.contains("Timed out"),
        "{reason}"
    );
    run.observer.detail_cache().clear();
    let detail = run.detail().await;
    assert!(matches!(detail, Err(PrReadError::MergeQueue(_))));
    lock(&run.github).withheld = None;
    run.reads();
    run.run(window).await;
    // It is the only one left to read.
    assert_eq!(run.reads(), [Read::Pull(1)]);
    assert_eq!((place(1).await, notice().await), (at(1), None));

    // The list fails. The one that left waits for the next try with its peer, and its readers hear of the event at once.
    lock(&run.github).line_up(&[(2, 1), (1, 2)]);
    run.observer.refresh_project(run.project);
    run.run(Duration::from_secs(1)).await;
    run.warm().await;
    lock(&run.github).line_up(&[(1, 1)]);
    lock(&run.github).refuse = Some((503, "Service unavailable"));
    run.deliver("pull_request", dequeued());
    run.run(window).await;
    assert_eq!((run.published, run.reads()), (1, vec![Read::Open]));
    assert_eq!((place(1).await, place(2).await), (at(2), at(1)));
    lock(&run.github).refuse = None;
    run.run(window).await;
    assert_eq!(run.reads(), [Read::Open]);
    assert_eq!((place(1).await, place(2).await), (at(1), OUT));
    run.run(MINUTE).await;
    assert_eq!(run.reads(), []);
}

/// The one enters while the only stored member leaves, and GitHub fails to tell its place once. Its row says "not queued"
/// then, so only the retry itself knows that there is something to read.
#[laravel::test(app = crate::app::testing)]
async fn a_failed_entry_is_read_again_when_nobody_is_stored_as_queued(_app: Application) {
    let mut run = lined_up(&[(2, 1)]).await;
    assert_eq!((place(1).await, place(2).await), (OUT, at(1)));
    lock(&run.github).line_up(&[(1, 1)]);
    lock(&run.github).withheld = Some(1);
    run.deliver("pull_request", queue_event("dequeued", 2, "main"));
    run.deliver("pull_request", queue_event("enqueued", 1, "main"));
    run.run(Duration::from_secs(6)).await;
    assert_eq!((run.published, run.reads()), (1, vec![Read::Open]));
    assert_eq!((place(1).await, place(2).await), (OUT, OUT));
    assert!(notice().await.unwrap().contains("Timed out"));

    // GitHub recovers and sends nothing. A reader who comes first sees the place of that moment.
    lock(&run.github).withheld = None;
    lock(&run.github).line_up(&[(3, 1), (1, 2)]);
    assert_eq!(run.detail().await.unwrap()["mergeQueuePosition"], 2);
    lock(&run.github).line_up(&[(1, 1)]);
    run.reads();
    run.run(Duration::from_secs(6)).await;
    assert_eq!((run.published, run.reads()), (2, vec![Read::Pull(1)]));
    assert_eq!((place(1).await, notice().await), (at(1), None));
    assert_eq!(run.detail().await.unwrap()["mergeQueuePosition"], 1);
    run.reads();
    run.run(MINUTE).await;
    assert_eq!((run.published, run.reads()), (2, vec![]));
}

/// GitHub leaves a whole pull request out of the first list of a Project that has no source yet.
#[laravel::test(app = crate::app::testing)]
async fn a_gap_in_the_first_list_is_told_and_is_no_exit(_app: Application) {
    let mut run = Loop::start().await;
    lock(&run.github).gap = Some(1);
    assert!(store::list_sources().await.unwrap().is_empty());
    run.run(MINUTE).await;
    assert_eq!(run.reads(), [Read::Open, Read::Closed]);
    assert_eq!((run.published, run.rows().await), (1, 1));
    let sync = store::sync_summary().await.unwrap();
    assert!(sync.degraded);
    assert_eq!(sync.synced_projects, 0);
    let told = sync.notice.unwrap();
    assert!(told.contains("Timed out for [REDACTED]"), "{told}");
    assert!(!told.contains("ghs_"), "{told}");

    // The next sync that sees every pull request ends the notice.
    lock(&run.github).gap = None;
    run.run(PERIOD).await;
    assert_eq!((notice().await, run.rows().await), (None, 2));
    assert_eq!(store::sync_summary().await.unwrap().synced_projects, 1);

    // Later gaps, in a full sync and in a queue's read, leave the known places alone and say that they may be old.
    lock(&run.github).each = BTreeMap::from([(1, json!({})), (2, json!({}))]);
    lock(&run.github).line_up(&[(1, 1), (2, 2)]);
    run.observer.refresh_project(run.project);
    run.run(Duration::from_secs(1)).await;
    run.reads();
    lock(&run.github).gap = Some(1);
    run.observer.refresh_project(run.project);
    run.run(Duration::from_secs(1)).await;
    assert_eq!(run.reads(), [Read::Open, Read::Closed]);
    assert_eq!(place(1).await, at(1));
    assert!(store::queue_error(run.project, 1).await.unwrap().is_some());
    lock(&run.github).gap = None;
    run.run(Duration::from_secs(6)).await;
    assert_eq!(run.reads(), [Read::Pull(1)]);
    assert!(store::queue_error(run.project, 1).await.unwrap().is_none());
}

/// A webhook can be the first that the Hub reads of a Project. Its failure must not look healthy either.
#[laravel::test(app = crate::app::testing)]
async fn a_gap_in_the_first_summary_is_told(_app: Application) {
    let mut run = Loop::start().await;
    run.tick = Instant::now() + PERIOD;
    lock(&run.github).gap = Some(1);
    run.deliver("pull_request", queue_event("enqueued", 1, "main"));
    run.run(Duration::from_secs(6)).await;
    assert_eq!(run.reads(), [Read::Pull(1), Read::Open, Read::Closed]);
    assert!(notice().await.unwrap().contains("Timed out"));
}

/// GitHub names every member of a rebuilt queue. Wherever they are in the list, they are never read one by one.
#[laravel::test(app = crate::app::testing)]
async fn a_rebuilt_queue_beyond_the_first_page_is_read_in_a_batch(_app: Application) {
    let window = Duration::from_secs(6);
    let mut run = lined_up(&[(3, 1), (4, 2)]).await;
    // #1 and #2 fill the first page.
    lock(&run.github).page = 2;
    lock(&run.github).line_up(&[(4, 1), (3, 2)]);
    run.deliver("merge_group", group_event("destroyed", 3));
    run.deliver("merge_group", group_event("checks_requested", 4));
    run.run(window).await;
    assert_eq!((run.published, run.reads()), (1, vec![Read::Open; 2]));
    assert_eq!((place(3).await, place(4).await), (at(2), at(1)));

    // Both merged: only a look at every open pull request shows that they are gone, and then each has its own read.
    lock(&run.github).line_up(&[]);
    for number in [3, 4] {
        lock(&run.github).each.get_mut(&number).unwrap()["state"] = json!("MERGED");
        run.deliver("pull_request", queue_event("closed", number, "main"));
    }
    run.run(window).await;
    let reads = [Read::Open, Read::Open, Read::Pull(3), Read::Pull(4)];
    assert_eq!(run.reads(), reads);
    assert_eq!((place(3).await, place(4).await), (OUT, OUT));
}

/// The members `deep` and `deeper` of the queue of `main` are the last of a list of one pull request a page, more than two
/// steps behind its start. Neither the order nor the page size changes.
async fn deep_queue() -> (Loop, i64, i64) {
    let mut run = Loop::start().await;
    let deep = QUEUE_PAGES as i64 * 2 + 3;
    let deeper = deep + 1;
    for number in 1..=deeper {
        let own = json!({"baseRefName": "main"});
        lock(&run.github).each.insert(number, own);
    }
    lock(&run.github).line_up(&[(deep, 1), (deeper, 2)]);
    run.run(MINUTE).await;
    lock(&run.github).page = 1;
    run.warm().await;
    (run, deep, deeper)
}

/// The position that the detail of `number` shows.
async fn shown(run: &Loop, number: i64) -> Value {
    let (cache, repository) = (run.observer.detail_cache(), repository());
    let detail = fetch_pr_detail(&run.cache, cache, API, run.project, &repository, number);
    detail.await.unwrap()["mergeQueuePosition"].clone()
}

/// One delivery is enough to reach members at the end of a long list. The look goes on where it stopped, one bounded step at
/// a time, also after a failure, and reads nobody one by one but the last one left.
#[laravel::test(app = crate::app::testing)]
async fn a_long_list_is_read_in_steps_until_the_queue_is_found(_app: Application) {
    let window = Duration::from_secs(6);
    let step = || vec![Read::Open; QUEUE_PAGES];
    let (mut run, deep, deeper) = deep_queue().await;
    lock(&run.github).line_up(&[(deeper, 1), (deep, 2)]);
    run.deliver("merge_group", group_event("destroyed", deep));
    run.run(window).await;
    assert_eq!(run.reads(), step());
    assert_eq!((place(deep).await, place(deeper).await), (at(1), at(2)));

    // GitHub is down for the second step, which loses no page of the first.
    lock(&run.github).refuse = Some((503, "Service unavailable"));
    run.run(Duration::from_secs(5)).await;
    assert_eq!(run.reads(), [Read::Open]);
    lock(&run.github).refuse = None;
    run.run(Duration::from_secs(5)).await;
    assert_eq!(run.reads(), step());

    // Readers have both details open, as they were before the move, when the last step finds them.
    lock(&run.github).line_up(&[(deep, 1), (deeper, 2)]);
    let before = (shown(&run, deep).await, shown(&run, deeper).await);
    assert_eq!(before, (json!(1), json!(2)));
    lock(&run.github).line_up(&[(deeper, 1), (deep, 2)]);
    run.reads();
    run.published = 0;
    run.run(Duration::from_secs(5)).await;
    let last = [vec![Read::Open; 3], vec![Read::Pull(deeper)]].concat();
    assert_eq!((run.published, run.reads()), (1, last));
    assert_eq!((place(deep).await, place(deeper).await), (at(2), at(1)));
    let after = (shown(&run, deep).await, shown(&run, deeper).await);
    assert_eq!(after, (json!(2), json!(1)));
    run.reads();
    run.run(MINUTE).await;
    assert_eq!((run.published, run.reads()), (1, vec![]));
}

/// Events that keep coming during such a look never send it back, and members that it had passed by then are looked for once
/// more after it.
#[laravel::test(app = crate::app::testing)]
async fn steady_events_never_starve_a_long_look(_app: Application) {
    let seconds = Duration::from_secs;
    let (mut run, deep, deeper) = deep_queue().await;
    // Two more members are in the reach of the second step.
    let (near, next) = (QUEUE_PAGES as i64 + 3, QUEUE_PAGES as i64 + 4);
    let line = [(near, 1), (next, 2), (deep, 3), (deeper, 4)];
    lock(&run.github).line_up(&line);
    run.deliver("merge_group", group_event("destroyed", deep));
    run.run(seconds(7)).await;
    // The second step finds them at ten seconds. This event is read at twelve, and the third step comes at fifteen.
    run.deliver("merge_group", group_event("destroyed", near));
    run.run(seconds(4)).await;
    assert_eq!((place(near).await, place(next).await), (at(1), at(2)));
    lock(&run.github).line_up(&[(next, 1), (near, 2), (deeper, 3), (deep, 4)]);
    run.run(seconds(5)).await;
    assert_eq!((place(deep).await, place(deeper).await), (at(4), at(3)));
    assert_eq!((place(near).await, place(next).await), (at(1), at(2)));
    run.run(seconds(11)).await;
    assert_eq!((place(near).await, place(next).await), (at(2), at(1)));
    let singles: Vec<Read> = run
        .reads()
        .into_iter()
        .filter(|read| *read != Read::Open)
        .collect();
    assert_eq!(singles, [Read::Pull(deeper), Read::Pull(next)]);
    run.run(MINUTE).await;
    assert_eq!(run.reads(), []);
}

/// GitHub names both peers that a long look is still looking for. It finds them where it is, and nobody is read twice.
#[laravel::test(app = crate::app::testing)]
async fn events_about_pending_peers_are_left_to_the_look(_app: Application) {
    let seconds = Duration::from_secs;
    let (mut run, deep, deeper) = deep_queue().await;
    assert_eq!(
        (shown(&run, deep).await, shown(&run, deeper).await),
        (json!(1), json!(2))
    );
    run.reads();
    lock(&run.github).line_up(&[(deeper, 1), (deep, 2)]);
    run.deliver("merge_group", group_event("destroyed", deep));
    run.run(seconds(3)).await;
    // Read at eight seconds, between the first step and the second, with two steps to go.
    run.deliver("merge_group", group_event("destroyed", deep));
    run.deliver("merge_group", group_event("checks_requested", deeper));
    run.run(seconds(6)).await;
    assert_eq!(run.reads(), vec![Read::Open; QUEUE_PAGES]);
    run.run(seconds(2)).await;
    assert_eq!(run.reads(), vec![Read::Open; QUEUE_PAGES]);
    // The last step comes at fifteen. The one that is left then has its own read.
    run.published = 0;
    run.run(seconds(5)).await;
    let last = [vec![Read::Open; 3], vec![Read::Pull(deeper)]].concat();
    assert_eq!((run.published, run.reads()), (1, last));
    assert_eq!((place(deep).await, place(deeper).await), (at(2), at(1)));
    assert_eq!(
        (shown(&run, deep).await, shown(&run, deeper).await),
        (json!(2), json!(1))
    );
}

/// The connection fails for long, so the look waits long. An event about those it looks for makes it try again.
#[laravel::test(app = crate::app::testing)]
async fn an_event_about_a_pending_peer_wakes_a_look_that_waits(_app: Application) {
    let (mut run, deep, deeper) = deep_queue().await;
    lock(&run.github).line_up(&[(deeper, 1), (deep, 2)]);
    run.deliver("merge_group", group_event("destroyed", deep));
    run.run(Duration::from_secs(6)).await;
    lock(&run.github).refuse = Some((503, "Service unavailable"));
    run.run(3 * MINUTE).await;
    lock(&run.github).refuse = None;
    run.reads();
    run.deliver("merge_group", group_event("destroyed", deep));
    run.deliver("merge_group", group_event("destroyed", deeper));
    run.run(Duration::from_secs(16)).await;
    let steps = [vec![Read::Open; QUEUE_PAGES + 3], vec![Read::Pull(deeper)]].concat();
    assert_eq!(run.reads(), steps);
    assert_eq!((place(deep).await, place(deeper).await), (at(2), at(1)));
}

/// No webhook arrives. The safety sync reads only the start of a long list and leaves its known members to such a look.
#[laravel::test(app = crate::app::testing)]
async fn the_safety_sync_reaches_a_queue_at_the_end_of_a_long_list(_app: Application) {
    let (mut run, deep, deeper) = deep_queue().await;
    lock(&run.github).line_up(&[(deeper, 1), (deep, 2)]);
    run.run(PERIOD).await;
    assert_eq!((place(deep).await, place(deeper).await), (at(2), at(1)));
    let reads = run.reads();
    let singles = reads.iter().filter(|read| matches!(read, Read::Pull(_)));
    assert_eq!(singles.count(), 1, "{reads:?}");
}

/// GitHub refuses a whole list because of the merge queue, in a full sync and after a webhook. The stored places stay, and the
/// list says that they may be old until a list succeeds.
#[laravel::test(app = crate::app::testing)]
async fn a_rejected_list_is_told_until_one_succeeds(_app: Application) {
    let window = Duration::from_secs(6);
    let mut run = lined_up(&[(2, 1), (1, 2)]).await;
    assert_eq!(notice().await, None);
    for hinted in [false, true] {
        let start = |run: &Loop| {
            if hinted {
                run.deliver("merge_group", group_event("destroyed", 2));
            } else {
                run.observer.refresh_all();
            }
        };
        run.reads();
        run.published = 0;
        let (one, two) = (place(1).await, place(2).await);
        lock(&run.github).rejected = true;
        start(&run);
        run.run(window).await;
        assert_eq!((run.published, run.reads()), (1, vec![Read::Open]));
        let sync = store::sync_summary().await.unwrap();
        assert!(sync.degraded, "{hinted}");
        let told = sync.notice.unwrap();
        assert!(
            told.contains("mergeQueueEntry refused for [REDACTED]"),
            "{told}"
        );
        assert!(!told.contains("ghs_"), "{told}");
        assert_eq!((place(1).await, place(2).await), (one, two));
        // The lookup of a row from before the refusal says so too.
        assert!(store::queue_error(run.project, 1).await.unwrap().is_some());

        // A webhook's list is read again on its own.
        lock(&run.github).rejected = false;
        lock(&run.github).line_up(&[(1, 1), (2, 2)]);
        if !hinted {
            start(&run);
        }
        run.run(window).await;
        assert_eq!((run.published, notice().await), (2, None), "{hinted}");
        assert_eq!((place(1).await, place(2).await), (at(1), at(2)));
        assert!(store::queue_error(run.project, 1).await.unwrap().is_none());
    }
}

/// While GitHub goes on refusing, the failed summary of a pull request that no row knows is no recovery of the others.
#[laravel::test(app = crate::app::testing)]
async fn a_failed_new_pull_request_never_hides_a_refused_list(_app: Application) {
    let mut run = lined_up(&[(2, 1), (1, 2)]).await;
    lock(&run.github).rejected = true;
    run.observer.refresh_all();
    run.run(Duration::from_secs(1)).await;
    let refused = async |run: &Loop| {
        let error = store::queue_error(run.project, 1).await.unwrap();
        let error = error.expect("the lookup of an old row fails");
        assert!(error.contains("refused for [REDACTED]"), "{error}");
        assert!(notice().await.unwrap().contains(&error));
        assert_eq!((place(1).await, place(2).await), (at(2), at(1)));
    };
    refused(&run).await;
    run.reads();
    run.deliver(
        "pull_request",
        json!({"action": "opened", "pull_request": {"number": 9}}),
    );
    run.run(Duration::from_secs(6)).await;
    assert_eq!(run.reads(), [Read::Pull(9)]);
    let unknown = store::find_by_repository_and_number("client/app", 9).await;
    assert!(unknown.unwrap().is_none());
    refused(&run).await;

    // The summary of the new one succeeds. That says nothing about the others yet.
    lock(&run.github).each.insert(9, json!({}));
    lock(&run.github).rejected = false;
    run.run(MINUTE).await;
    assert_eq!(place(9).await, OUT);
    refused(&run).await;
    run.observer.refresh_all();
    run.run(Duration::from_secs(1)).await;
    assert!(store::queue_error(run.project, 1).await.unwrap().is_none());
    assert_eq!(notice().await, None);
}

/// The very first list of a Project is refused as a whole, before any page could give it a source.
#[laravel::test(app = crate::app::testing)]
async fn a_rejected_first_list_is_told(_app: Application) {
    let mut run = Loop::start().await;
    lock(&run.github).rejected = true;
    run.run(MINUTE).await;
    assert_eq!((run.published, run.rows().await), (1, 0));
    assert!(notice().await.unwrap().contains("mergeQueueEntry refused"));
    lock(&run.github).rejected = false;
    run.run(PERIOD).await;
    assert_eq!((notice().await, run.rows().await), (None, 2));
}

#[laravel::test(app = crate::app::testing)]
async fn refused_grants_are_tried_once_per_installation(_app: Application) {
    use crate::github::{pull_requests::read_token, read_cache::Permission};

    let run = Loop::start().await;
    let repo = Repository::parse("client/app").unwrap();
    lock(&run.github)
        .grants
        .retain(|grant| *grant != "merge_queues");
    for _ in 0..2 {
        for permission in [Permission::Contents, Permission::Checks] {
            run.cache.token(API, &repo, permission).await.unwrap();
        }
        let (_, _, permission) = read_token(&run.cache, API, &repo, Permission::PullRequests)
            .await
            .unwrap();
        assert_eq!(permission, Permission::PullRequestsUnqueued);
        let github = lock(&run.github);
        assert_eq!(github.lookups, 1);
        // Contents, checks, two refused grants and the unqueued grant.
        assert_eq!(github.mints.len(), 5);
    }
    run.cache.forget(&repo);
    lock(&run.github).grants.push("merge_queues");
    let (_, _, permission) = read_token(&run.cache, API, &repo, Permission::PullRequests)
        .await
        .unwrap();
    assert_eq!(permission, Permission::PullRequests);
    assert_eq!(lock(&run.github).lookups, 2);
}
