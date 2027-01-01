//! `ci:jobs` over HTTP on seeded records.

use std::net::{IpAddr, Ipv4Addr};

use axum::http::{Method, StatusCode};
use chrono::{DateTime, TimeDelta, Utc};
use laravel::Application;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    api::tests::{HubRequests, github::project, state},
    app::testing,
    db::{self, access as grants, actions as adb, scaleset_macos as mdb},
};

const ORBIT: i64 = 1_486_801_149;
const SHOP: i64 = 9001;
const READER: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 60));

fn job(id: i64, name: Option<&str>, created_at: DateTime<Utc>) -> adb::Job {
    adb::Job {
        job_id: id,
        name: name.map(Into::into),
        labels: vec!["orbit-linux".into()],
        status: adb::Status::Queued,
        created_at,
        started_at: None,
        completed_at: None,
        runner_id: None,
        runner_name: None,
        conclusion: None,
        read_at: created_at,
    }
}

fn ended(job: adb::Job, conclusion: &str, runner: i64) -> adb::Job {
    adb::Job {
        status: adb::Status::Completed,
        started_at: Some(job.created_at),
        completed_at: Some(job.created_at + TimeDelta::minutes(5)),
        runner_id: Some(runner),
        runner_name: Some(format!("runner-{runner}")),
        conclusion: Some(conclusion.into()),
        ..job
    }
}

async fn store(repository_id: i64, run_id: i64, workflow: &str, jobs: Vec<adb::Job>) {
    attempt(repository_id, run_id, 1, workflow, jobs).await;
}

async fn attempt(
    repository_id: i64,
    run_id: i64,
    run_attempt: i64,
    workflow: &str,
    jobs: Vec<adb::Job>,
) {
    let now = Utc::now();
    let attempt = adb::Attempt {
        repository_id,
        run_id,
        run_attempt,
        workflow: workflow.into(),
        head_sha: "0123456789abcdef0123456789abcdef01234567".into(),
        event: "pull_request".into(),
        pull_request: Some(330),
        status: adb::Status::InProgress,
        completed_at: None,
        read_at: now,
    };
    let observed = [adb::Observed { attempt, jobs }];
    let progress = adb::Progress {
        reconciled_at: Some(now),
        discovered_from: Some(now - TimeDelta::hours(24)),
        discovery: adb::Discovery::Done,
    };
    adb::record(repository_id, &observed, &progress, now)
        .await
        .unwrap();
}

/// Two observed repositories whose names the Hub knows.
async fn sources() {
    let now = Utc::now();
    for id in [ORBIT, SHOP] {
        adb::add_source(id, 20, now).await.unwrap();
    }
    orbit_hub_core::testing::ensure_node("nick").await;
    mdb::insert_set(
        &mdb::NewSetRecord {
            id: Uuid::new_v4(),
            node: "nick",
            organization: "acme",
            organization_id: 1,
            installation_id: 20,
            repository: "acme/shop",
            repository_id: SHOP,
            scale_set_name: "shop",
            runner_group_id: 1,
            owner_name: "shop",
        },
        now,
    )
    .await
    .unwrap();
}

async fn get(app: &Application, query: &str) -> (StatusCode, Value) {
    let uri = format!("/api/v1/ci/jobs{query}");
    let res = app.request(Method::GET, &uri).await;
    (res.status(), serde_json::from_str(&res.text()).unwrap())
}

async fn page(app: &Application, query: &str) -> Value {
    let (status, body) = get(app, query).await;
    assert_eq!(status, StatusCode::OK, "{query}: {body}");
    body
}

fn ids(body: &Value) -> Vec<i64> {
    let jobs = body["data"].as_array().unwrap().iter();
    jobs.map(|job| job["job_id"].as_i64().unwrap()).collect()
}

fn minutes_ago(minutes: i64) -> DateTime<Utc> {
    Utc::now() - TimeDelta::minutes(minutes)
}

#[laravel::test(app = testing)]
async fn jobs_have_names_and_pages_hold_while_jobs_arrive(app: Application) {
    state(&app).await;
    sources().await;
    let many = (1..=52).map(|id| job(id, Some(&format!("job {id}")), minutes_ago(200 - id)));
    store(ORBIT, 1, "CI", many.collect()).await;
    store(ORBIT, 2, "CI", vec![job(900, None, minutes_ago(300))]).await;

    let first = page(&app, "").await;
    assert_eq!(ids(&first), (3..=52).rev().collect::<Vec<_>>());
    assert_eq!(first["meta"]["more"], true);
    assert_eq!(first["data"][0]["name"], "job 52");
    assert_eq!(first["data"][0]["repository"], "hardimpactdev/orbit");
    assert_eq!(first["data"][0]["status"], "queued");

    store(ORBIT, 3, "CI", vec![job(901, Some("late"), Utc::now())]).await;
    let cursor = first["meta"]["next_cursor"].as_str().unwrap();
    let second = page(&app, &format!("?cursor={cursor}")).await;
    assert_eq!(ids(&second), [2, 1, 900]);
    assert_eq!(second["data"][2]["name"], Value::Null, "an old row reads");
    assert_eq!(second["meta"]["more"], false);
    assert_eq!(second["meta"]["next_cursor"], Value::Null);
    let newest = page(&app, "?limit=1").await;
    assert_eq!(
        (ids(&newest), &newest["meta"]["more"]),
        (vec![901], &json!(true))
    );
}

#[laravel::test(app = testing)]
async fn each_filter_narrows_the_list_and_another_is_refused(app: Application) {
    state(&app).await;
    sources().await;
    let named = |id, minutes| job(id, Some("rust"), minutes_ago(minutes));
    store(
        ORBIT,
        1,
        "CI",
        // Two jobs with the same name, of which one is run again below. Which one that was is not known.
        vec![
            ended(named(1, 50), "success", 7),
            ended(named(2, 40), "failure", 5),
        ],
    )
    .await;
    // Older than the Hub keeps: it is not in the list, also when asked for.
    let old = job(9, Some("old"), Utc::now() - TimeDelta::days(31));
    store(
        ORBIT,
        2,
        "Deploy to prod",
        vec![ended(named(3, 30), "success", 6), old],
    )
    .await;
    store(SHOP, 3, "CI", vec![named(4, 20)]).await;
    // The only one of its name is run again: one job, with its latest attempt.
    let lint = |id, minutes| job(id, Some("lint"), minutes_ago(minutes));
    store(ORBIT, 4, "CI", vec![ended(lint(6, 70), "failure", 8)]).await;
    attempt(ORBIT, 4, 2, "CI", vec![ended(lint(7, 60), "success", 8)]).await;
    attempt(ORBIT, 1, 2, "CI", vec![ended(named(5, 10), "success", 5)]).await;

    let time = |minutes| {
        minutes_ago(minutes)
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    };
    for (query, expected) in [
        (String::new(), vec![5, 4, 3, 2, 1, 7]),
        ("?state=queued".into(), vec![4]),
        ("?state=completed&result=success".into(), vec![5, 3, 1, 7]),
        ("?result=failure".into(), vec![2]),
        ("?repository=Acme/Shop".into(), vec![4]),
        ("?workflow=Deploy%20to%20prod".into(), vec![3]),
        ("?runner=runner-5".into(), vec![5, 2]),
        ("?runner=runner-8".into(), vec![7]),
        (format!("?created_from={}", time(25)), vec![5, 4]),
        (format!("?created_before={}", time(25)), vec![3, 2, 1, 7]),
        (
            "?created_from=2020-01-01T00:00:00Z".into(),
            vec![5, 4, 3, 2, 1, 7],
        ),
    ] {
        assert_eq!(ids(&page(&app, &query).await), expected, "{query}");
    }
    assert_eq!(
        page(&app, "?runner=runner-8").await["data"][0]["run_attempt"],
        2
    );
    for query in [
        "?limit=51",
        "?limit=0",
        "?state=waiting",
        "?result=red",
        "?repository=acme/blog",
        "?created_from=yesterday",
        "?cursor=zz",
        "?cursor=61",
        "?page=2",
    ] {
        let (status, body) = get(&app, query).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{query}: {body}");
        assert_eq!(body["error"]["code"], "validation.failed", "{query}");
    }
}

#[laravel::test(app = testing)]
async fn a_refusal_is_told_with_the_last_good_read_and_never_as_no_jobs(app: Application) {
    state(&app).await;
    sources().await;
    store(ORBIT, 1, "CI", vec![]).await;
    let retry = Utc::now() + TimeDelta::minutes(20);
    adb::mark_rate_limited(ORBIT, retry, "github.rate_limited", Utc::now())
        .await
        .unwrap();
    let body = page(&app, "").await;
    assert_eq!(body["data"], json!([]));
    let [shop, orbit] = &**body["meta"]["repositories"].as_array().unwrap() else {
        panic!("{body}")
    };
    assert_eq!(orbit["state"], "rate_limited");
    assert_eq!(orbit["refusal_code"], "github.rate_limited");
    assert_eq!(orbit["retry_at"], json!(retry));
    let read = adb::source(ORBIT).await.unwrap().unwrap();
    assert_eq!(
        orbit["observed_at"],
        json!(read.last_reconciled_at.unwrap())
    );
    // Never read: nobody knows of a good read, or of a refusal.
    assert_eq!(shop["state"], "unknown");
    assert_eq!(shop["observed_at"], Value::Null);
    assert_eq!(shop["refusal_code"], Value::Null);
}

/// A webhook makes the Hub read one head commit. That GitHub answers this does not say what else happened since the refusal.
#[laravel::test(app = testing)]
async fn a_read_of_one_head_does_not_take_a_refusal_back(app: Application) {
    state(&app).await;
    sources().await;
    store(ORBIT, 1, "CI", vec![]).await;
    let good = adb::source(ORBIT).await.unwrap().unwrap();
    let good = good.last_reconciled_at.unwrap();
    for (code, told) in [
        ("github.secondary_rate_limited", "rate_limited"),
        ("github.forbidden", "unknown"),
    ] {
        let now = Utc::now();
        if told == "rate_limited" {
            adb::mark_rate_limited(ORBIT, now, code, now).await.unwrap();
        } else {
            adb::mark_unknown(ORBIT, code, now).await.unwrap();
        }
        adb::record(ORBIT, &[], &adb::Progress::default(), Utc::now())
            .await
            .unwrap();
        let body = page(&app, "").await;
        let orbit = &body["meta"]["repositories"][1];
        assert_eq!(orbit["observed_at"], json!(good));
        assert_eq!(orbit["refusal_code"], code);
        assert_eq!(orbit["state"], told);
        assert_eq!(orbit["retry_at"], Value::Null, "GitHub answers again");
    }
    store(ORBIT, 2, "CI", vec![]).await;
    let body = page(&app, "").await;
    let orbit = &body["meta"]["repositories"][1];
    assert_eq!(orbit["state"], "current", "all of it was read");
    assert_eq!(orbit["refusal_code"], Value::Null);
}

#[laravel::test(app = testing)]
async fn a_limited_reader_sees_only_the_repositories_of_its_projects(app: Application) {
    state(&app).await;
    sources().await;
    let now = Utc::now();
    store(ORBIT, 1, "CI", vec![job(1, Some("secret plan"), now)]).await;
    store(SHOP, 2, "CI", vec![job(2, Some("rust"), now)]).await;
    for (name, ip) in [("mini", "10.44.0.60"), ("shark", "10.44.0.61")] {
        grants::insert_operator_node(name, ip, "linux", now)
            .await
            .unwrap();
    }
    grants::add_grant("mini", "shark", now).await.unwrap();
    let read = async |query: &str| {
        let uri = format!("/api/v1/ci/jobs{query}");
        let res = app.request(Method::GET, &uri).with_ip(READER).await;
        let body: Value = serde_json::from_str(&res.text()).unwrap();
        (res.status(), body)
    };
    let (_, body) = read("").await;
    assert_eq!(body["data"], json!([]));
    assert_eq!(
        body["meta"]["repositories"],
        json!([]),
        "it reaches none yet"
    );

    let shop = project("shop", "SHO", "acme/shop", "github_app").await;
    project("orbit", "ORB", "hardimpactdev/orbit", "github_app").await;
    db::sql("UPDATE projects SET node = (SELECT id FROM nodes WHERE name = 'shark') WHERE id = ?1")
        .unwrap()
        .bind(shop.id)
        .statement()
        .await
        .unwrap();
    let (_, body) = read("").await;
    assert_eq!(ids(&body), [2]);
    let repositories = body["meta"]["repositories"].as_array().unwrap();
    assert_eq!(repositories.len(), 1);
    assert_eq!(repositories[0]["repository"], "acme/shop");
    assert!(!body.to_string().contains("secret plan"));
    // One that it does not reach is refused exactly as one that does not exist.
    let (hidden, missing) = (
        read("?repository=hardimpactdev/orbit").await,
        read("?repository=acme/none").await,
    );
    assert_eq!(hidden.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(hidden, missing);
    // Hub access reaches both.
    assert_eq!(ids(&page(&app, "").await).len(), 2);
}
