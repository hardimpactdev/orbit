//! The Actions observer against a fake GitHub reached through the Hub's configured GitHub base: startup and
//! scheduled passes, every job transition, reruns, incomplete and changing page sets, the per-pass budget and its
//! committed checkpoint, rate limits, lost authorization, coalesced refreshes, and the summary `github:app:show`
//! reports.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use laravel::http::client::{self, FakeHandler, HttpFake, Request};
use serde_json::{Value, json};

use super::*;
use crate::db::actions::{self as store, SourceState};
use crate::github::tests::TEST_KEY;
use orbit_hub_test_support::github::store_app;

/// The fake GitHub's base, set as the Hub's `github_api` the way `ORBIT_GITHUB_API_URL` sets it.
const API: &str = "http://github.fake";
const REPOSITORY: i64 = ORBIT.repository_id;
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const CREATED: &str = "2026-12-16T10:00:00Z";
const UPDATED: &str = "2026-12-16T10:05:00Z";

fn testing() -> laravel::Application {
    crate::app::testing_with(|state| state.github_api = API.into())
}

async fn api() -> String {
    laravel::container::resolve::<crate::AppState>()
        .await
        .unwrap()
        .github_api
        .to_string()
}

fn time(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .unwrap()
        .with_timezone(&Utc)
}

#[derive(Clone, Debug)]
struct FakeJob {
    id: i64,
    status: &'static str,
    conclusion: Option<&'static str>,
    runner: Option<i64>,
}

fn job(id: i64, status: &'static str) -> FakeJob {
    FakeJob {
        id,
        status,
        conclusion: None,
        runner: None,
    }
}

#[derive(Clone, Debug)]
struct FakeAttempt {
    status: &'static str,
    conclusion: Option<&'static str>,
    jobs: Vec<FakeJob>,
}

fn attempt(status: &'static str, jobs: Vec<FakeJob>) -> FakeAttempt {
    FakeAttempt {
        status,
        conclusion: None,
        jobs,
    }
}

type Hook = Box<dyn FnMut(&str, &mut World) + Send>;

/// GitHub's Actions state for one repository, and the faults to answer before it.
#[derive(Default)]
struct World {
    runs: BTreeMap<i64, BTreeMap<u32, FakeAttempt>>,
    /// Answered once each, in order, to the first request whose URL contains the pattern.
    faults: Vec<(String, client::FakeResponse)>,
    hook: Option<Hook>,
}

impl World {
    fn put(&mut self, run_id: i64, number: u32, attempt: FakeAttempt) {
        self.runs.entry(run_id).or_default().insert(number, attempt);
    }

    fn fault(&mut self, pattern: &str, reply: client::FakeResponse) {
        self.faults.push((pattern.to_owned(), reply));
    }

    fn run_json(&self, run_id: i64, number: u32) -> Value {
        let a = &self.runs[&run_id][&number];
        json!({
            "id": run_id,
            "run_attempt": number,
            "repository": {"id": REPOSITORY},
            "workflow_id": 7,
            "name": "CI",
            "head_sha": SHA,
            "head_branch": "main",
            "event": "pull_request",
            "status": a.status,
            "conclusion": a.conclusion,
            "pull_requests": [{"number": 281}],
            "created_at": CREATED,
            "updated_at": UPDATED,
            "run_started_at": CREATED,
            "head_commit": {"message": "payload never kept"},
        })
    }

    fn job_json(run_id: i64, number: u32, j: &FakeJob) -> Value {
        let started = j.runner.map(|_| "2026-12-16T10:01:00Z");
        let completed = (j.status == "completed").then_some("2026-12-16T10:04:00Z");
        json!({
            "id": j.id,
            "run_id": run_id,
            "run_attempt": number,
            "name": format!("job {}", j.id),
            "workflow_name": "CI",
            "head_sha": SHA,
            "labels": ["self-hosted", "linux"],
            "status": j.status,
            "conclusion": j.conclusion,
            "runner_id": j.runner.unwrap_or(0),
            "runner_name": j.runner.map_or(String::new(), |r| format!("runner-{r}")),
            "created_at": "2026-12-16T10:00:10Z",
            "started_at": started,
            "completed_at": completed,
            "steps": [{"name": "step output never kept", "number": 1}],
        })
    }

    fn answer(&mut self, request: &Request) -> FakeHandler {
        let url = request.url().to_owned();
        if let Some(mut hook) = self.hook.take() {
            hook(&url, self);
            self.hook.get_or_insert(hook);
        }
        if let Some(i) = self
            .faults
            .iter()
            .position(|(p, _)| url.contains(p.as_str()))
        {
            return self.faults.remove(i).1.into();
        }
        let rest = url.strip_prefix(API).unwrap_or_default();
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        let param = |name: &str| {
            query
                .split('&')
                .find_map(|pair| pair.strip_prefix(&format!("{name}=")))
                .map(str::to_owned)
        };
        let page: usize = param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
        if path == "/app/installations/164772419/access_tokens" {
            return mint_reply().into();
        }
        let Some(runs) = path.strip_prefix("/repositories/1486801149/actions/runs") else {
            return 418.into();
        };
        let segments: Vec<&str> = runs.split('/').filter(|s| !s.is_empty()).collect();
        match segments.as_slice() {
            [] => {
                let rows: Vec<Value> = self
                    .runs
                    .iter()
                    .rev()
                    .filter(|_| param("head_sha").is_none_or(|sha| sha == SHA))
                    .map(|(id, attempts)| self.run_json(*id, *attempts.keys().last().unwrap()))
                    .collect();
                json!({
                    "total_count": rows.len(),
                    "workflow_runs": rows.into_iter().skip((page - 1) * 100).take(100).collect::<Vec<_>>(),
                })
                .into()
            }
            [id] => {
                let id: i64 = id.parse().unwrap();
                match self.runs.get(&id).and_then(|a| a.keys().last()) {
                    Some(number) => self.run_json(id, *number).into(),
                    None => 404.into(),
                }
            }
            [id, "attempts", number, rest @ ..] => {
                let (id, number): (i64, u32) = (id.parse().unwrap(), number.parse().unwrap());
                let Some(a) = self.runs.get(&id).and_then(|a| a.get(&number)) else {
                    return 404.into();
                };
                match rest {
                    [] => self.run_json(id, number).into(),
                    ["jobs"] => json!({
                        "total_count": a.jobs.len(),
                        "jobs": a.jobs.iter().skip((page - 1) * 100).take(100)
                            .map(|j| Self::job_json(id, number, j)).collect::<Vec<_>>(),
                    })
                    .into(),
                    _ => 418.into(),
                }
            }
            _ => 418.into(),
        }
    }
}

fn mint_reply() -> Value {
    json!({
        "token": "ghs_observer_token",
        "expires_at": (Utc::now() + TimeDelta::minutes(59)).to_rfc3339(),
        "permissions": {"actions": "read", "metadata": "read"},
        "repository_selection": "selected",
        "repositories": [{"id": REPOSITORY, "full_name": "hardimpactdev/orbit"}],
    })
}

/// A fake GitHub, the observer under test and its clock.
struct Harness {
    world: Arc<Mutex<World>>,
    http: HttpFake,
    observer: Arc<ActionsObserver>,
    now: Arc<Mutex<DateTime<Utc>>>,
    api: String,
}

impl Harness {
    async fn new(limits: Limits) -> Self {
        store_app(TEST_KEY).await;
        let world = Arc::new(Mutex::new(World::default()));
        let answering = Arc::clone(&world);
        let http = client::fake()
            .with(&format!("{API}/*"), move |request: &Request| {
                answering
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .answer(request)
            })
            .prevent_stray_requests();
        // In step with the real clock, which GitHub's own reset times are compared with.
        let now = Arc::new(Mutex::new(
            DateTime::from_timestamp(Utc::now().timestamp(), 0).unwrap(),
        ));
        let reading = Arc::clone(&now);
        let clock: Clock = Arc::new(move || *reading.lock().unwrap());
        orbit_github_api::GitHubApi::resolve_current()
            .await
            .set_clock(Arc::clone(&clock));
        let observer = Arc::new(ActionsObserver::new(vec![ORBIT], limits, clock));
        Self {
            world,
            http,
            observer,
            now,
            api: api().await,
        }
    }

    fn world(&self) -> std::sync::MutexGuard<'_, World> {
        self.world.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn now(&self) -> DateTime<Utc> {
        *self.now.lock().unwrap()
    }

    fn advance_to(&self, at: DateTime<Utc>) {
        *self.now.lock().unwrap() = at;
    }

    async fn reconcile(&self) -> Option<DateTime<Utc>> {
        self.observer.reconcile(&self.api).await
    }

    async fn tick(&self) -> Option<DateTime<Utc>> {
        self.observer.tick(&self.api).await
    }

    /// The requests sent so far, as `METHOD path?query` without the base.
    fn sent(&self) -> Vec<String> {
        self.http
            .sent()
            .iter()
            .map(|r| {
                format!(
                    "{} {}",
                    r.method(),
                    r.url().strip_prefix(API).unwrap_or(r.url())
                )
            })
            .collect()
    }

    async fn source(&self) -> store::Source {
        store::source(REPOSITORY).await.unwrap().unwrap()
    }
}

fn stored_attempt(
    run_id: i64,
    number: i64,
    status: store::Status,
    read_at: DateTime<Utc>,
) -> store::Attempt {
    store::Attempt {
        repository_id: REPOSITORY,
        run_id,
        run_attempt: number,
        workflow: "CI".into(),
        head_sha: SHA.into(),
        event: "pull_request".into(),
        pull_request: Some(281),
        status,
        completed_at: (status == store::Status::Completed).then(|| time(UPDATED)),
        read_at,
    }
}

fn stored_job(
    id: i64,
    status: store::Status,
    runner: Option<i64>,
    conclusion: Option<&str>,
    read_at: DateTime<Utc>,
) -> store::Job {
    store::Job {
        job_id: id,
        name: Some(format!("job {id}")),
        labels: vec!["self-hosted".into(), "linux".into()],
        status,
        created_at: time("2026-12-16T10:00:10Z"),
        started_at: runner.map(|_| time("2026-12-16T10:01:00Z")),
        completed_at: (status == store::Status::Completed).then(|| time("2026-12-16T10:04:00Z")),
        runner_id: runner,
        runner_name: runner.map(|r| format!("runner-{r}")),
        conclusion: conclusion.map(str::to_owned),
        read_at,
    }
}

fn completed_job(id: i64, conclusion: &'static str) -> FakeJob {
    FakeJob {
        id,
        status: "completed",
        conclusion: Some(conclusion),
        runner: Some(5),
    }
}

fn finished(jobs: Vec<FakeJob>, conclusion: &'static str) -> FakeAttempt {
    FakeAttempt {
        status: "completed",
        conclusion: Some(conclusion),
        jobs,
    }
}

#[laravel::test(app = testing)]
async fn startup_pass_records_every_job_attempt_and_marks_the_source_current() {
    let h = Harness::new(Limits::default()).await;
    h.world().put(
        11,
        1,
        finished(vec![completed_job(110, "success")], "success"),
    );
    h.world()
        .put(12, 1, attempt("queued", vec![job(120, "queued")]));
    let now = h.now();

    // The worker's first act is the startup pass; it then waits for the next tick.
    let observer = Arc::clone(&h.observer);
    let api = h.api.clone();
    tokio::select! {
        () = async move { observer.run(&api).await } => unreachable!("the observer never returns"),
        () = async {
            while store::source(REPOSITORY).await.unwrap().and_then(|s| s.last_reconciled_at).is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } => {}
    }

    assert_eq!(
        store::attempt(REPOSITORY, 11, 1).await.unwrap(),
        Some(stored_attempt(11, 1, store::Status::Completed, now))
    );
    assert_eq!(
        store::jobs(REPOSITORY, 11, 1).await.unwrap(),
        vec![stored_job(
            110,
            store::Status::Completed,
            Some(5),
            Some("success"),
            now
        )]
    );
    assert_eq!(
        store::attempt(REPOSITORY, 12, 1).await.unwrap(),
        Some(stored_attempt(12, 1, store::Status::Queued, now))
    );
    assert_eq!(
        store::jobs(REPOSITORY, 12, 1).await.unwrap(),
        vec![stored_job(120, store::Status::Queued, None, None, now)]
    );
    let source = h.source().await;
    assert_eq!(source.state, SourceState::Current);
    assert_eq!(source.installation_id, ORBIT.installation_id);
    assert_eq!(source.last_reconciled_at, Some(now));
    assert_eq!(source.discovery, None);
    assert_eq!(source.last_refusal_code, None);
    // Everything went to the configured base: the fake GitHub, never api.github.com.
    assert!(h.http.sent().iter().all(|r| r.url().starts_with(API)));
}

#[laravel::test(app = testing)]
async fn scheduled_pass_converges_a_job_no_webhook_announced() {
    let h = Harness::new(Limits::default()).await;
    h.reconcile().await;
    assert_eq!(h.source().await.state, SourceState::Current);
    assert!(store::active_attempts(REPOSITORY).await.unwrap().is_empty());

    // A run starts; GitHub sends no webhook (workflow_job and workflow_run stay unsubscribed).
    h.world().put(
        21,
        1,
        attempt(
            "in_progress",
            vec![FakeJob {
                runner: Some(9),
                ..job(210, "in_progress")
            }],
        ),
    );
    h.advance_to(h.now() + TimeDelta::minutes(2));
    let tick = h.now();
    h.reconcile().await;

    assert_eq!(
        store::attempt(REPOSITORY, 21, 1).await.unwrap(),
        Some(stored_attempt(21, 1, store::Status::InProgress, tick))
    );
    assert_eq!(
        store::jobs(REPOSITORY, 21, 1).await.unwrap(),
        vec![stored_job(
            210,
            store::Status::InProgress,
            Some(9),
            None,
            tick
        )]
    );
    assert_eq!(h.source().await.last_reconciled_at, Some(tick));
    let deliveries = crate::db::sql("SELECT COUNT(*) FROM github_webhook_deliveries")
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap();
    assert_eq!(deliveries, Some(0));
}

#[laravel::test(app = testing)]
async fn a_job_moves_from_queued_to_assigned_to_completed() {
    let h = Harness::new(Limits::default()).await;
    h.world()
        .put(31, 1, attempt("queued", vec![job(310, "queued")]));
    let first = h.now();
    h.reconcile().await;
    assert_eq!(
        store::jobs(REPOSITORY, 31, 1).await.unwrap(),
        vec![stored_job(310, store::Status::Queued, None, None, first)]
    );

    // A runner takes the job.
    h.world().put(
        31,
        1,
        attempt(
            "in_progress",
            vec![FakeJob {
                runner: Some(5),
                ..job(310, "in_progress")
            }],
        ),
    );
    h.advance_to(first + TimeDelta::minutes(2));
    let second = h.now();
    h.reconcile().await;
    assert_eq!(
        store::attempt(REPOSITORY, 31, 1).await.unwrap(),
        Some(stored_attempt(31, 1, store::Status::InProgress, second))
    );
    assert_eq!(
        store::jobs(REPOSITORY, 31, 1).await.unwrap(),
        vec![stored_job(
            310,
            store::Status::InProgress,
            Some(5),
            None,
            second
        )]
    );

    // The job completes while the run attempt still runs: the attempt stays active.
    h.world().put(
        31,
        1,
        attempt("in_progress", vec![completed_job(310, "success")]),
    );
    h.advance_to(second + TimeDelta::minutes(2));
    let third = h.now();
    h.reconcile().await;
    assert_eq!(
        store::attempt(REPOSITORY, 31, 1)
            .await
            .unwrap()
            .unwrap()
            .status,
        store::Status::InProgress
    );
    assert_eq!(store::active_attempts(REPOSITORY).await.unwrap().len(), 1);

    // Only GitHub reporting the run attempt completed finishes it.
    h.world().put(
        31,
        1,
        finished(vec![completed_job(310, "success")], "success"),
    );
    h.advance_to(third + TimeDelta::minutes(2));
    let fourth = h.now();
    h.reconcile().await;
    assert_eq!(
        store::attempt(REPOSITORY, 31, 1).await.unwrap(),
        Some(stored_attempt(31, 1, store::Status::Completed, fourth))
    );
    assert_eq!(
        store::jobs(REPOSITORY, 31, 1).await.unwrap(),
        vec![stored_job(
            310,
            store::Status::Completed,
            Some(5),
            Some("success"),
            third
        )]
    );
    assert!(store::active_attempts(REPOSITORY).await.unwrap().is_empty());

    // A finished attempt is not read again.
    let before = h.sent().len();
    h.reconcile().await;
    assert!(
        h.sent()[before..].iter().all(|r| !r.contains("/runs/31")),
        "{:?}",
        &h.sent()[before..]
    );
}

#[laravel::test(app = testing)]
async fn a_skipped_job_is_stored_completed_with_its_conclusion() {
    let h = Harness::new(Limits::default()).await;
    let skipped = FakeJob {
        id: 410,
        status: "completed",
        conclusion: Some("skipped"),
        runner: None,
    };
    h.world().put(41, 1, finished(vec![skipped], "success"));
    let now = h.now();
    h.reconcile().await;
    assert_eq!(
        store::jobs(REPOSITORY, 41, 1).await.unwrap(),
        vec![stored_job(
            410,
            store::Status::Completed,
            None,
            Some("skipped"),
            now
        )]
    );
    assert_eq!(
        store::attempt(REPOSITORY, 41, 1).await.unwrap(),
        Some(stored_attempt(41, 1, store::Status::Completed, now))
    );
}

#[laravel::test(app = testing)]
async fn a_cancelled_run_stores_its_cancelled_jobs_and_finishes() {
    let h = Harness::new(Limits::default()).await;
    h.world().put(
        51,
        1,
        attempt(
            "in_progress",
            vec![FakeJob {
                runner: Some(5),
                ..job(510, "in_progress")
            }],
        ),
    );
    h.reconcile().await;
    h.world().put(
        51,
        1,
        finished(vec![completed_job(510, "cancelled")], "cancelled"),
    );
    h.advance_to(h.now() + TimeDelta::minutes(2));
    let now = h.now();
    h.reconcile().await;
    assert_eq!(
        store::attempt(REPOSITORY, 51, 1).await.unwrap(),
        Some(stored_attempt(51, 1, store::Status::Completed, now))
    );
    assert_eq!(
        store::jobs(REPOSITORY, 51, 1).await.unwrap(),
        vec![stored_job(
            510,
            store::Status::Completed,
            Some(5),
            Some("cancelled"),
            now
        )]
    );
}

#[laravel::test(app = testing)]
async fn a_rerun_is_recorded_as_a_new_attempt_beside_the_finished_one() {
    let h = Harness::new(Limits::default()).await;
    h.world().put(
        61,
        1,
        finished(vec![completed_job(610, "failure")], "failure"),
    );
    let first = h.now();
    h.reconcile().await;

    h.world()
        .put(61, 2, attempt("queued", vec![job(620, "queued")]));
    h.advance_to(first + TimeDelta::minutes(2));
    let second = h.now();
    h.reconcile().await;

    assert_eq!(
        store::attempt(REPOSITORY, 61, 1).await.unwrap(),
        Some(stored_attempt(61, 1, store::Status::Completed, first))
    );
    assert_eq!(
        store::jobs(REPOSITORY, 61, 1).await.unwrap(),
        vec![stored_job(
            610,
            store::Status::Completed,
            Some(5),
            Some("failure"),
            first
        )]
    );
    assert_eq!(
        store::attempt(REPOSITORY, 61, 2).await.unwrap(),
        Some(stored_attempt(61, 2, store::Status::Queued, second))
    );
    assert_eq!(
        store::jobs(REPOSITORY, 61, 2).await.unwrap(),
        vec![stored_job(620, store::Status::Queued, None, None, second)]
    );
}

/// `count` finished runs, newest last, each with one job.
fn many_finished(world: &mut World, first: i64, count: i64) {
    for id in first..first + count {
        world.put(
            id,
            1,
            finished(vec![completed_job(id * 10, "success")], "success"),
        );
    }
}

async fn stored_attempts() -> i64 {
    crate::db::sql("SELECT COUNT(*) FROM ci_actions_attempts")
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

fn pages(sent: &[String]) -> Vec<String> {
    sent.iter()
        .filter(|r| r.contains("/actions/runs?created"))
        .map(|r| {
            r.rsplit_once("page=")
                .map(|(_, page)| page.to_owned())
                .unwrap()
        })
        .collect()
}

#[laravel::test(app = testing)]
async fn a_partial_page_stores_nothing_from_it_and_is_read_again() {
    let h = Harness::new(Limits {
        new_attempts: 1000,
        ..Limits::default()
    })
    .await;
    many_finished(&mut h.world(), 1000, 150);
    // Page 2 answers 30 of the 50 runs its count leaves for it.
    let short: Vec<Value> = (1000..1030)
        .rev()
        .map(|id| h.world().run_json(id, 1))
        .collect();
    h.world().fault(
        "page=2",
        client::response().json(json!({"total_count": 150, "workflow_runs": short})),
    );
    let now = h.now();
    h.reconcile().await;

    assert_eq!(stored_attempts().await, 100);
    let source = h.source().await;
    assert_eq!(source.last_reconciled_at, None);
    assert_eq!(
        source.discovery,
        Some(store::Cursor {
            since: now - WINDOW,
            page: 2,
            total: 150,
            newest_run: 1149,
        })
    );

    // The next pass reads that page again from the committed position, then checks the first page.
    let before = h.sent().len();
    h.reconcile().await;
    assert_eq!(pages(&h.sent()[before..]), vec!["2", "1"]);
    assert_eq!(stored_attempts().await, 150);
    assert_eq!(h.source().await.last_reconciled_at, Some(now));
    assert_eq!(h.source().await.discovery, None);
}

#[laravel::test(app = testing)]
async fn an_exhausted_budget_resumes_from_the_committed_checkpoint() {
    let h = Harness::new(Limits {
        active_attempts: 100,
        new_attempts: 100,
    })
    .await;
    many_finished(&mut h.world(), 2000, 250);
    let began = h.now();
    h.reconcile().await;

    // One page fits the budget; the second would pass it and waits.
    assert_eq!(pages(&h.sent()), vec!["1", "2"]);
    assert_eq!(stored_attempts().await, 100);
    let checkpoint = store::Cursor {
        since: began - WINDOW,
        page: 2,
        total: 250,
        newest_run: 2249,
    };
    let source = h.source().await;
    assert_eq!(source.discovery, Some(checkpoint));
    assert_eq!(source.last_reconciled_at, None);
    assert_eq!(source.state, SourceState::Current);

    h.advance_to(began + TimeDelta::minutes(2));
    let before = h.sent().len();
    h.reconcile().await;
    assert_eq!(pages(&h.sent()[before..]), vec!["2", "3"]);
    assert_eq!(stored_attempts().await, 200);
    assert_eq!(
        h.source().await.discovery,
        Some(store::Cursor {
            page: 3,
            ..checkpoint
        })
    );

    h.advance_to(began + TimeDelta::minutes(4));
    let done = h.now();
    let before = h.sent().len();
    h.reconcile().await;
    assert_eq!(pages(&h.sent()[before..]), vec!["3", "1"]);
    assert_eq!(stored_attempts().await, 250);
    let source = h.source().await;
    assert_eq!(source.discovery, None);
    assert_eq!(source.last_reconciled_at, Some(done));
    // The resumed scan kept its first bound.
    let bounds: std::collections::BTreeSet<String> = h
        .sent()
        .iter()
        .filter_map(|r| {
            r.split_once("created=")
                .map(|(_, rest)| rest.split('&').next().unwrap().to_owned())
        })
        .collect();
    assert_eq!(bounds.len(), 1, "{bounds:?}");
}

#[laravel::test(app = testing)]
async fn a_page_set_that_changes_during_the_pass_leaves_it_incomplete() {
    let h = Harness::new(Limits::default()).await;
    many_finished(&mut h.world(), 3000, 3);
    // A new run appears after the scan's first read of page 1.
    let mut reads = 0;
    h.world().hook = Some(Box::new(move |url: &str, world: &mut World| {
        if url.contains("created=") {
            reads += 1;
            // Before the final re-read of the first page.
            if reads == 2 {
                world.put(3999, 1, attempt("queued", vec![job(39990, "queued")]));
            }
        }
    }));
    h.reconcile().await;

    let source = h.source().await;
    assert_eq!(source.last_reconciled_at, None);
    assert_eq!(source.discovery, None, "the next pass starts over");
    assert_eq!(source.state, SourceState::Current);
    assert_eq!(stored_attempts().await, 3);

    h.world().hook = None;
    h.advance_to(h.now() + TimeDelta::minutes(2));
    let now = h.now();
    h.reconcile().await;
    assert_eq!(h.source().await.last_reconciled_at, Some(now));
    assert_eq!(stored_attempts().await, 4);
}

fn primary_limit(reset: DateTime<Utc>) -> client::FakeResponse {
    client::response()
        .status(403)
        .header("x-ratelimit-limit", "5000")
        .header("x-ratelimit-remaining", "0")
        .header("x-ratelimit-used", "5000")
        .header("x-ratelimit-reset", &reset.timestamp().to_string())
        .json(json!({"message": "API rate limit exceeded"}))
}

#[laravel::test(app = testing)]
async fn a_rate_limit_is_honoured_until_its_retry_time() {
    let h = Harness::new(Limits::default()).await;
    h.world()
        .put(71, 1, attempt("queued", vec![job(710, "queued")]));
    let reset = h.now() + TimeDelta::minutes(10);
    h.world().fault("created=", primary_limit(reset));
    let deferred = h.reconcile().await;

    assert_eq!(deferred, Some(reset));
    let source = h.source().await;
    assert_eq!(source.state, SourceState::RateLimited);
    assert_eq!(source.retry_after, Some(reset));
    assert_eq!(
        source.last_refusal_code.as_deref(),
        Some("github.rate_limited")
    );
    assert_eq!(stored_attempts().await, 0);

    // Before the reset neither a tick nor a requested refresh reaches GitHub; the request waits.
    let before = h.sent().len();
    h.advance_to(reset - TimeDelta::seconds(1));
    assert_eq!(h.reconcile().await, Some(reset));
    h.observer.refresh(REPOSITORY, Some(SHA));
    assert_eq!(h.observer.serve_requests(&h.api).await, Some(reset));
    assert_eq!(h.sent().len(), before);

    // At the reset the waiting refresh runs: a full pass and the requested head.
    h.advance_to(reset);
    assert_eq!(h.observer.serve_requests(&h.api).await, None);
    let after = &h.sent()[before..];
    assert!(after.iter().any(|r| r.contains("head_sha=")), "{after:?}");
    assert!(after.iter().any(|r| r.contains("created=")), "{after:?}");
    let source = h.source().await;
    assert_eq!(source.state, SourceState::Current);
    assert_eq!(source.retry_after, None);
    assert_eq!(source.last_reconciled_at, Some(reset));
    assert_eq!(
        store::attempt(REPOSITORY, 71, 1).await.unwrap(),
        Some(stored_attempt(71, 1, store::Status::Queued, reset))
    );
    assert_eq!(h.observer.serve_requests(&h.api).await, None);
}

#[laravel::test(app = testing)]
async fn a_secondary_limit_without_a_retry_time_backs_off_doubling_up_to_fifteen_minutes() {
    let h = Harness::new(Limits::default()).await;
    let mut waits = Vec::new();
    for _ in 0..6 {
        h.world().fault(
            "created=",
            client::response()
                .status(403)
                .json(json!({"message": "You have exceeded a secondary rate limit."})),
        );
        let now = h.now();
        let retry = h.reconcile().await.unwrap();
        waits.push((retry - now).num_minutes());
        let source = h.source().await;
        assert_eq!(source.state, SourceState::RateLimited);
        assert_eq!(source.retry_after, Some(retry));
        assert_eq!(
            source.last_refusal_code.as_deref(),
            Some("github.secondary_rate_limited")
        );
        h.advance_to(retry);
    }
    assert_eq!(waits, vec![1, 2, 4, 8, 15, 15]);

    // A complete read ends the streak: the next unstated limit waits a minute again.
    h.reconcile().await;
    assert_eq!(h.source().await.state, SourceState::Current);
    h.world().fault("created=", client::response().status(429));
    let now = h.now();
    assert_eq!(h.reconcile().await, Some(now + TimeDelta::minutes(1)));
}

/// A test query built at run time; the store takes only static SQL.
fn leak(sql: String) -> &'static str {
    Box::leak(sql.into_boxed_str())
}

async fn columns(table: &str) -> Vec<String> {
    crate::db::sql("SELECT name FROM pragma_table_info(?1) ORDER BY cid")
        .unwrap()
        .bind(table)
        .select()
        .await
        .unwrap()
        .iter()
        .map(|r| r.try_get::<String>(0).unwrap())
        .collect()
}

#[laravel::test(app = testing)]
async fn stored_rows_hold_no_payload_or_credential_material() {
    let h = Harness::new(Limits::default()).await;
    h.world().put(
        81,
        1,
        finished(vec![completed_job(810, "success")], "success"),
    );
    h.world()
        .put(82, 1, attempt("queued", vec![job(820, "queued")]));
    h.reconcile().await;
    assert_eq!(stored_attempts().await, 2);

    assert_eq!(
        columns("ci_actions_attempts").await,
        [
            "repository_id",
            "run_id",
            "run_attempt",
            "workflow",
            "head_sha",
            "event",
            "pull_request",
            "status",
            "completed_at",
            "read_at"
        ]
    );
    assert_eq!(
        columns("ci_actions_jobs").await,
        [
            "repository_id",
            "run_id",
            "run_attempt",
            "job_id",
            "labels",
            "status",
            "created_at",
            "started_at",
            "completed_at",
            "runner_id",
            "runner_name",
            "conclusion",
            "read_at",
            "name",
            "replaced"
        ]
    );
    let mut text = String::new();
    for table in [
        "ci_actions_sources",
        "ci_actions_attempts",
        "ci_actions_jobs",
    ] {
        let cols = columns(table).await;
        let select = cols
            .iter()
            .map(|c| format!("COALESCE(CAST({c} AS TEXT), '')"))
            .collect::<Vec<_>>()
            .join(" || '|' || ");
        for row in crate::db::sql(leak(format!("SELECT {select} FROM {table}")))
            .unwrap()
            .select()
            .await
            .unwrap()
        {
            text.push_str(&row.try_get::<String>(0).unwrap());
            text.push('\n');
        }
    }
    assert!(text.contains("runner-5"), "{text}");
    for secret in [
        "ghs_observer_token",
        "Bearer",
        "BEGIN",
        "step output",
        "payload never kept",
        "steps",
        "head_commit",
    ] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
}

/// Every row of every table except the observation records, as text.
async fn everything_else() -> BTreeMap<String, Vec<String>> {
    let tables: Vec<String> = crate::db::sql(
        "SELECT name FROM sqlite_master WHERE type = 'table'
         AND name NOT LIKE 'ci_actions_%' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )
    .unwrap()
    .select()
    .await
    .unwrap()
    .iter()
    .map(|r| r.try_get::<String>(0).unwrap())
    .collect();
    let mut all = BTreeMap::new();
    for table in tables {
        let cols = columns(&table).await;
        let select = cols
            .iter()
            .map(|c| format!("quote(\"{c}\")"))
            .collect::<Vec<_>>()
            .join(" || '|' || ");
        let mut rows: Vec<String> =
            crate::db::sql(leak(format!("SELECT {select} FROM \"{table}\"")))
                .unwrap()
                .select()
                .await
                .unwrap()
                .iter()
                .map(|r| r.try_get::<String>(0).unwrap_or_default())
                .collect();
        rows.sort();
        all.insert(table, rows);
    }
    all
}

#[laravel::test(app = testing)]
async fn observation_claims_no_capacity_and_starts_no_runner() {
    let h = Harness::new(Limits::default()).await;
    h.world()
        .put(91, 1, attempt("queued", vec![job(910, "queued")]));
    h.world().put(
        92,
        1,
        attempt(
            "in_progress",
            vec![FakeJob {
                runner: Some(3),
                ..job(920, "in_progress")
            }],
        ),
    );
    let before = everything_else().await;
    h.reconcile().await;
    h.observer.refresh(REPOSITORY, Some(SHA));
    h.observer.serve_requests(&h.api).await;
    assert_eq!(store::active_attempts(REPOSITORY).await.unwrap().len(), 2);

    // Only the installation token and Actions reads: no runner registration, scale set, job acquisition or write.
    for request in h.sent() {
        assert!(
            request == "POST /app/installations/164772419/access_tokens"
                || request.starts_with("GET /repositories/1486801149/actions/runs"),
            "{request}"
        );
    }
    // No runner, scale set, capacity or placement record changed.
    let after = everything_else().await;
    for table in after
        .keys()
        .filter(|t| t.starts_with("ci_scaleset") || t.contains("runner") || t.contains("capacity"))
    {
        assert_eq!(before[table], after[table], "{table}");
    }
}

#[laravel::test(app = testing)]
async fn task_merge_and_deploy_state_is_identical_before_and_after_observation() {
    let h = Harness::new(Limits::default()).await;
    h.world().put(
        93,
        1,
        finished(vec![completed_job(930, "success")], "success"),
    );
    h.world()
        .put(94, 1, attempt("queued", vec![job(940, "queued")]));
    let before = everything_else().await;
    assert!(before.contains_key("deployments") && before.contains_key("operations"));
    h.reconcile().await;
    h.world().put(
        94,
        1,
        finished(vec![completed_job(940, "failure")], "failure"),
    );
    h.advance_to(h.now() + TimeDelta::minutes(2));
    h.reconcile().await;
    assert_eq!(stored_attempts().await, 2);
    assert_eq!(everything_else().await, before);
}

#[laravel::test(app = testing)]
async fn lost_authorization_marks_the_source_unknown_until_access_returns() {
    let h = Harness::new(Limits::default()).await;
    h.world()
        .put(95, 1, attempt("queued", vec![job(950, "queued")]));
    let first = h.now();
    h.reconcile().await;
    assert_eq!(h.source().await.state, SourceState::Current);

    // The installation is suspended: the reads answer 401, the cached token is dropped, the mint answers 404.
    h.world().fault(
        "/attempts/1?",
        client::response()
            .status(401)
            .json(json!({"message": "Bad credentials"})),
    );
    h.world()
        .fault("/attempts/1", client::response().status(401));
    h.advance_to(first + TimeDelta::minutes(2));
    assert_eq!(h.reconcile().await, None);
    let source = h.source().await;
    assert_eq!(source.state, SourceState::Unknown);
    assert_eq!(
        source.last_refusal_code.as_deref(),
        Some("github.unauthenticated")
    );
    assert_eq!(source.last_reconciled_at, Some(first));
    // Facts stay as last read.
    assert_eq!(
        store::attempt(REPOSITORY, 95, 1).await.unwrap(),
        Some(stored_attempt(95, 1, store::Status::Queued, first))
    );

    h.world()
        .fault("access_tokens", client::response().status(404));
    h.advance_to(first + TimeDelta::minutes(4));
    h.reconcile().await;
    let source = h.source().await;
    assert_eq!(source.state, SourceState::Unknown);
    assert_eq!(
        source.last_refusal_code.as_deref(),
        Some("github.not_found")
    );

    // Access returns: the next tick reconciles in full and the source is current again.
    h.world().put(
        95,
        1,
        finished(vec![completed_job(950, "success")], "success"),
    );
    h.advance_to(first + TimeDelta::minutes(6));
    let back = h.now();
    h.reconcile().await;
    let source = h.source().await;
    assert_eq!(source.state, SourceState::Current);
    assert_eq!(source.last_reconciled_at, Some(back));
    assert_eq!(
        store::attempt(REPOSITORY, 95, 1).await.unwrap(),
        Some(stored_attempt(95, 1, store::Status::Completed, back))
    );
}

#[laravel::test(app = testing)]
async fn an_outage_longer_than_discovery_leaves_a_gap_and_a_shorter_one_none() {
    let h = Harness::new(Limits::default()).await;
    let first = h.now();
    h.reconcile().await;
    let source = h.source().await;
    assert_eq!(source.observed_from, Some(first - super::WINDOW));

    let refuse = || {
        h.world()
            .fault("actions/runs", client::response().status(404));
    };
    refuse();
    h.advance_to(first + TimeDelta::hours(1));
    h.reconcile().await;
    assert_eq!(h.source().await.state, SourceState::Unknown);
    h.advance_to(first + TimeDelta::hours(20));
    let second = h.now();
    h.reconcile().await;
    assert_eq!(store::gaps().await.unwrap(), []);

    refuse();
    h.advance_to(second + TimeDelta::hours(1));
    h.reconcile().await;
    h.advance_to(second + TimeDelta::hours(30));
    h.reconcile().await;
    let [gap] = &*store::gaps().await.unwrap() else {
        panic!("one gap")
    };
    assert_eq!(gap.started_at, second);
    assert_eq!(gap.ended_at, second + TimeDelta::hours(6));
    assert_eq!(gap.refusal_code.as_deref(), Some("github.not_found"));
}

/// A hint for one head succeeds minutes after a refusal. Only the next scheduled pass covers the time, with the requests it
/// always makes.
#[laravel::test(app = testing)]
async fn a_refusal_stands_until_a_reconciliation_covers_it() {
    let h = Harness::new(Limits::default()).await;
    let run = || finished(vec![completed_job(700, "success")], "success");
    h.world().put(70, 1, run());
    let first = h.now();
    h.reconcile().await;
    let pass = async |minute| {
        h.advance_to(first + TimeDelta::minutes(minute));
        let before = h.sent().len();
        h.reconcile().await;
        h.sent().len() - before
    };
    let usual = pass(2).await;
    let good = h.now();

    h.world()
        .fault("actions/runs", client::response().status(404));
    pass(5).await;
    // The head has a run that the Hub did not know yet.
    h.world().put(71, 1, run());
    h.advance_to(first + TimeDelta::minutes(6));
    h.observer.refresh(REPOSITORY, Some(SHA));
    h.observer.serve_requests(&h.api).await;
    let source = h.source().await;
    assert_eq!(source.state, SourceState::Current, "GitHub answers");
    assert_eq!(source.last_reconciled_at, Some(good));
    assert!(source.last_refused_at.is_some());

    assert_eq!(pass(10).await, usual, "no further request");
    let source = h.source().await;
    assert_eq!(source.last_reconciled_at, Some(h.now()));
    assert_eq!(source.last_refused_at, None, "covered");
    assert_eq!(store::gaps().await.unwrap(), []);
}

#[laravel::test(app = testing)]
async fn a_refresh_requested_during_a_pass_yields_exactly_one_follow_up() {
    let h = Harness::new(Limits::default()).await;
    h.world()
        .put(96, 1, attempt("queued", vec![job(960, "queued")]));
    let observer: Arc<OnceLock<Arc<ActionsObserver>>> = Arc::new(OnceLock::new());
    let asking = Arc::clone(&observer);
    let mut asked = false;
    h.world().hook = Some(Box::new(move |url: &str, _: &mut World| {
        if url.contains("created=") && !asked {
            asked = true;
            let observer = asking.get().unwrap();
            // Three requests while the pass runs: two full refreshes and one head.
            observer.refresh(REPOSITORY, None);
            observer.refresh(REPOSITORY, None);
            observer.refresh(REPOSITORY, Some(SHA));
            // Neither a foreign repository nor a malformed head queues anything.
            observer.refresh(42, None);
            observer.refresh(REPOSITORY, Some("main"));
        }
    }));
    observer.set(Arc::clone(&h.observer)).unwrap();

    h.reconcile().await;
    let first = h.sent().len();
    assert!(h.observer.signalled().await, "the worker is woken once");
    assert!(!h.observer.signalled().await, "and only once");

    // The follow-up: one full pass with the head, never run while the first pass ran.
    h.observer.serve_requests(&h.api).await;
    let follow_up = h.sent()[first..].to_vec();
    assert_eq!(
        follow_up.iter().filter(|r| r.contains("head_sha=")).count(),
        1,
        "{follow_up:?}"
    );
    assert_eq!(pages(&follow_up), vec!["1"], "one full pass");

    // Nothing is left for another pass.
    let done = h.sent().len();
    h.observer.serve_requests(&h.api).await;
    assert_eq!(h.sent().len(), done);
    assert!(!h.observer.signalled().await);
}

#[laravel::test(app = testing)]
async fn an_observer_error_leaves_startup_and_github_app_show_working() {
    let h = Harness::new(Limits::default()).await;
    // GitHub fails every way that is not a refusal.
    h.world()
        .fault("access_tokens", client::response().status(502));
    h.world().fault("created=", client::response().status(500));
    h.world()
        .fault("created=", client::response().body("not json"));
    let observer = Arc::clone(&h.observer);
    let api = h.api.clone();
    // Startup: the worker survives the failed pass and keeps waiting for its next turn.
    let worker = laravel::task::spawn(async move { observer.run(&api).await });
    while h.sent().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(h.reconcile().await, None);
    assert_eq!(h.reconcile().await, None);
    assert!(!worker.is_finished());
    worker.abort();

    let source = h.source().await;
    assert_eq!(source.state, SourceState::Unknown);
    assert_eq!(source.last_reconciled_at, None);
    assert_eq!(source.last_refusal_code, None);

    let show = crate::api::github::show_data().await.unwrap();
    assert_eq!(show["status"], "registered");
    assert_eq!(show["events"], Value::Null);
    assert_eq!(show["webhook_events_ok"], false);
    assert_eq!(show["missing_events"], json!(crate::db::github::APP_EVENTS));
    assert_eq!(
        show["actions_observation"],
        json!([{
            "repository_id": REPOSITORY,
            "installation_id": ORBIT.installation_id,
            "state": "unknown",
            "last_reconciled_at": null,
            "active_attempts": 0,
            "last_refusal_code": null,
        }])
    );
}

#[laravel::test(app = testing)]
async fn github_app_show_reports_the_observation_summary_per_source() {
    let h = Harness::new(Limits::default()).await;
    // Before any pass: no source yet.
    let show = crate::api::github::show_data().await.unwrap();
    assert_eq!(show["actions_observation"], json!([]));

    h.world().put(
        97,
        1,
        finished(vec![completed_job(970, "success")], "success"),
    );
    h.world()
        .put(98, 1, attempt("queued", vec![job(980, "queued")]));
    h.world()
        .put(99, 1, attempt("in_progress", vec![job(990, "queued")]));
    let now = h.now();
    h.reconcile().await;
    let show = crate::api::github::show_data().await.unwrap();
    assert_eq!(
        show["actions_observation"],
        json!([{
            "repository_id": REPOSITORY,
            "installation_id": ORBIT.installation_id,
            "state": "current",
            "last_reconciled_at": now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "active_attempts": 2,
            "last_refusal_code": null,
        }])
    );
    // The readiness fields keep their meaning beside it.
    assert_eq!(show["webhook_events_ok"], false);
    assert_eq!(
        show["missing_events"].as_array().unwrap().len(),
        crate::db::github::APP_EVENTS.len()
    );
}

#[laravel::test(app = testing)]
async fn a_run_deleted_on_github_is_removed_while_the_source_stays_readable() {
    let h = Harness::new(Limits::default()).await;
    h.world()
        .put(100, 1, attempt("queued", vec![job(1000, "queued")]));
    h.reconcile().await;
    h.world().runs.remove(&100);
    h.reconcile().await;
    assert_eq!(store::attempt(REPOSITORY, 100, 1).await.unwrap(), None);
    assert_eq!(h.source().await.state, SourceState::Current);
}

#[laravel::test(app = testing)]
async fn a_scheduled_pass_removes_attempts_finished_over_thirty_days_ago_and_keeps_active_ones() {
    let h = Harness::new(Limits::default()).await;
    h.world().put(
        101,
        1,
        finished(vec![completed_job(1010, "success")], "success"),
    );
    h.world()
        .put(102, 1, attempt("queued", vec![job(1020, "queued")]));
    h.tick().await;
    assert_eq!(stored_attempts().await, 2);

    // Thirty days after GitHub reported run 101 completed; it has left GitHub's 24-hour listing.
    h.world().runs.remove(&101);
    h.advance_to(time(UPDATED) + store::RETENTION);
    let late = h.now();

    // Startup passes and requested refreshes never remove anything.
    h.reconcile().await;
    h.observer.refresh(REPOSITORY, Some(SHA));
    h.observer.serve_requests(&h.api).await;
    assert!(store::attempt(REPOSITORY, 101, 1).await.unwrap().is_some());

    // The scheduled pass does, with the jobs, and keeps the active attempt however old.
    h.tick().await;
    assert_eq!(store::attempt(REPOSITORY, 101, 1).await.unwrap(), None);
    assert!(store::jobs(REPOSITORY, 101, 1).await.unwrap().is_empty());
    assert_eq!(
        store::attempt(REPOSITORY, 102, 1).await.unwrap(),
        Some(stored_attempt(102, 1, store::Status::Queued, late))
    );
    assert_eq!(
        store::jobs(REPOSITORY, 102, 1).await.unwrap(),
        vec![stored_job(1020, store::Status::Queued, None, None, late)]
    );
    assert_eq!(h.source().await.last_reconciled_at, Some(late));
}

/// The head reads sent so far.
fn head_reads(h: &Harness) -> usize {
    h.sent().iter().filter(|r| r.contains("head_sha=")).count()
}

#[laravel::test(app = testing)]
async fn a_head_with_no_jobs_yet_is_retried_on_the_bounded_schedule_then_left_to_the_scheduled_pass()
 {
    let h = Harness::new(Limits::default()).await;
    let start = h.now();
    // A publication hint for a head GitHub has no run for yet.
    h.observer.refresh(REPOSITORY, Some(SHA));
    h.observer.serve_requests(&h.api).await;
    assert_eq!(head_reads(&h), 1);
    assert_eq!(h.observer.next_retry(), Some(start + HEAD_RETRIES[0]));

    // Nothing is read before a retry is due.
    h.advance_to(start + HEAD_RETRIES[0] - TimeDelta::seconds(1));
    h.observer.serve_requests(&h.api).await;
    assert_eq!(head_reads(&h), 1);

    // Each retry reads the head once, counted from the first read: 30 seconds, 2 minutes, 10 minutes.
    for (i, after) in HEAD_RETRIES.iter().enumerate() {
        h.advance_to(start + *after);
        h.observer.serve_requests(&h.api).await;
        assert_eq!(head_reads(&h), i + 2, "retry {i}");
        assert_eq!(
            h.observer.next_retry(),
            HEAD_RETRIES.get(i + 1).map(|next| start + *next)
        );
    }

    // Then the head is left to the scheduled pass: no further head read, and nothing is stored for it.
    h.advance_to(start + TimeDelta::hours(1));
    h.observer.serve_requests(&h.api).await;
    assert_eq!(head_reads(&h), 4);
    assert_eq!(stored_attempts().await, 0);
    let tick = h.sent().len();
    h.tick().await;
    assert_eq!(
        h.sent()[tick..]
            .iter()
            .filter(|r| r.contains("head_sha="))
            .count(),
        0
    );
}

#[laravel::test(app = testing)]
async fn a_head_whose_jobs_appear_ends_its_retries() {
    let h = Harness::new(Limits::default()).await;
    let start = h.now();
    h.observer.refresh(REPOSITORY, Some(SHA));
    h.observer.serve_requests(&h.api).await;
    assert_eq!(h.observer.next_retry(), Some(start + HEAD_RETRIES[0]));

    // GitHub reports the jobs before the first retry.
    h.world()
        .put(97, 1, attempt("queued", vec![job(970, "queued")]));
    h.advance_to(start + HEAD_RETRIES[0]);
    h.observer.serve_requests(&h.api).await;
    assert_eq!(head_reads(&h), 2);
    assert_eq!(h.observer.next_retry(), None);
    assert_eq!(
        store::jobs(REPOSITORY, 97, 1).await.unwrap(),
        vec![stored_job(
            970,
            store::Status::Queued,
            None,
            None,
            start + HEAD_RETRIES[0]
        )]
    );
}

#[laravel::test(app = testing)]
async fn a_failed_retry_read_still_counts_so_retries_stay_bounded() {
    let h = Harness::new(Limits::default()).await;
    let start = h.now();
    h.observer.refresh(REPOSITORY, Some(SHA));
    h.observer.serve_requests(&h.api).await;
    for after in HEAD_RETRIES {
        h.world().fault("head_sha=", client::response().status(502));
        h.advance_to(start + after);
        h.observer.serve_requests(&h.api).await;
    }
    assert_eq!(head_reads(&h), 4);
    assert_eq!(h.observer.next_retry(), None);
}

#[laravel::test(app = testing)]
async fn a_newer_head_is_refreshed_and_the_older_heads_records_are_kept() {
    const NEWER: &str = "89abcdef0123456789abcdef0123456789abcdef";
    let h = Harness::new(Limits::default()).await;
    h.world()
        .put(98, 1, attempt("queued", vec![job(980, "queued")]));
    h.observer.refresh(REPOSITORY, Some(SHA));
    h.observer.serve_requests(&h.api).await;
    let older = store::jobs(REPOSITORY, 98, 1).await.unwrap();
    assert_eq!(older.len(), 1);

    // The task republishes a newer head: that head is read, and the older head's records stay.
    h.observer.refresh(REPOSITORY, Some(NEWER));
    assert!(h.observer.wants(REPOSITORY, NEWER));
    h.observer.serve_requests(&h.api).await;
    assert!(
        h.sent()
            .iter()
            .any(|r| r.contains(&format!("head_sha={NEWER}")))
    );
    assert_eq!(store::jobs(REPOSITORY, 98, 1).await.unwrap(), older);
    assert_eq!(
        store::attempt(REPOSITORY, 98, 1)
            .await
            .unwrap()
            .map(|a| a.head_sha),
        Some(SHA.to_owned())
    );
}

#[laravel::test(app = testing)]
async fn repeat_hints_for_a_head_with_jobs_wait_out_cooldown() {
    let h = Harness::new(Limits::default()).await;
    let start = h.now();
    h.world()
        .put(99, 1, attempt("in_progress", vec![job(990, "in_progress")]));
    h.observer.refresh(REPOSITORY, Some(SHA));
    assert_eq!(h.observer.serve_requests(&h.api).await, None);
    assert_eq!(head_reads(&h), 1);

    // A second hint within HEAD_COOLDOWN is deferred without hitting GitHub.
    h.advance_to(start + TimeDelta::seconds(5));
    h.observer.refresh(REPOSITORY, Some(SHA));
    assert_eq!(
        h.observer.serve_requests(&h.api).await,
        Some(start + HEAD_COOLDOWN)
    );
    assert_eq!(head_reads(&h), 1);
    assert!(h.observer.wants(REPOSITORY, SHA));

    // Once the cooldown elapses, the deferred hint runs.
    h.advance_to(start + HEAD_COOLDOWN);
    assert_eq!(h.observer.serve_requests(&h.api).await, None);
    assert_eq!(head_reads(&h), 2);
}

#[laravel::test(app = testing)]
async fn active_in_progress_attempt_skips_latest_run_check_and_reconciled_discovery_is_incremental()
{
    let h = Harness::new(Limits::default()).await;
    let start = h.now();
    h.world().put(
        101,
        1,
        attempt("in_progress", vec![job(1010, "in_progress")]),
    );
    h.reconcile().await;

    // On the next tick, attempt 101 is still in progress: it reads /attempts/1 and /jobs, not /runs/101,
    // and recent discovery uses an incremental `created=>=` window near `last_reconciled_at` instead of 24h.
    h.advance_to(start + TimeDelta::minutes(5));
    let before = h.sent().len();
    h.reconcile().await;
    let tick = &h.sent()[before..];
    assert!(
        tick.iter().all(|r| !r.ends_with("/actions/runs/101")),
        "in-progress attempt should not poll GET /actions/runs/101: {tick:?}"
    );
    let expected_since = (start - DISCOVERY_OVERLAP)
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    assert!(
        tick.iter().any(|r| r.contains(&expected_since) || r.contains(&expected_since.replace(':', "%3A"))),
        "expected incremental discovery since {expected_since}, got {tick:?}"
    );
}
