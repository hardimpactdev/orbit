//! Focused tests for Hub Pull Requests projection, observer coalescing, uninstall purge, and HTTP read API.

use axum::http::{Method, StatusCode};
use chrono::{TimeDelta, Utc};
use laravel::Application;
use laravel::http::client::{self, FakeResponse, Request};
use orbit_github_pr::normalize::{HeadChecks, MergeQueue};
use orbit_github_pr::wire::{PullRequestCheckCounts, PullRequestState};
use serde_json::{Value, json};

use crate::api::tests::{call, state};
use crate::db::{
    projects::{self, ProjectFields},
    pull_requests::{self as store, Change, PrSource, SourceState, UpsertPullRequest},
};
use crate::github::pull_requests::{DetailCache, observe::PrObserver};
use crate::github::read_cache::ReadCache;
use orbit_hub_test_support::github::{TEST_KEY, store_app_with_secret};

const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

async fn seed_project(slug: &str, code: &str, repo: &str) -> projects::Project {
    let now = Utc::now();
    projects::insert_project(
        &ProjectFields {
            name: slug.to_uppercase(),
            slug: slug.to_owned(),
            code: code.to_owned(),
            kind: "app".to_owned(),
            repository_url: Some(format!("https://github.com/{repo}")),
            repository_identity: Some(format!("github.com/{repo}")),
            source_access: "github_app".to_owned(),
            default_branch: Some("main".to_owned()),
            root: None,
            node: None,
            instructions: None,
            mail: orbit_proto::DevelopmentMail::default(),
            php_version: None,
            bun_version: None,
        },
        now,
    )
    .await
    .expect("seed project")
}

fn sample_pr(
    project_id: i64,
    repository_id: i64,
    repo: &str,
    number: i64,
    pr_state: PullRequestState,
    updated_at: &str,
    head_sha: &str,
) -> UpsertPullRequest {
    UpsertPullRequest {
        project_id,
        repository_id,
        number,
        node_id: Some(format!("PR_{number}")),
        repository: repo.to_owned(),
        title: format!("PR #{number} feature"),
        url: format!("https://github.com/{repo}/pull/{number}"),
        state: pr_state,
        is_draft: false,
        head_branch: format!("feat/pr-{number}"),
        head_sha: head_sha.to_owned(),
        base_branch: "main".to_owned(),
        author: None,
        labels: Vec::new(),
        requested_reviewers: Vec::new(),
        requested_teams: Vec::new(),
        review_decision: Some("approved".to_owned()),
        checks: HeadChecks::Known {
            state: Some("passing".to_owned()),
            counts: Some(PullRequestCheckCounts {
                passed: 3,
                total: 3,
            }),
        },
        mergeability: Some("mergeable".to_owned()),
        queue: MergeQueue::Out,
        queue_error: None,
        additions: 12,
        deletions: 3,
        changed_files: 2,
        comment_count: 1,
        created_at: "2026-12-17T10:00:00Z".to_owned(),
        updated_at: updated_at.to_owned(),
        merged_at: (pr_state == PullRequestState::Merged)
            .then(|| "2026-12-17T11:00:00Z".to_owned()),
        closed_at: (pr_state != PullRequestState::Open).then(|| "2026-12-17T11:00:00Z".to_owned()),
        synced_at: Utc::now(),
    }
}

#[laravel::test(app = crate::app::testing)]
async fn list_filters_paginates_and_deduplicates_unchanged_upserts(app: Application) {
    let s = state(&app).await;
    let project = seed_project("orbit", "OR", "hardimpactdev/orbit").await;
    let now = Utc::now();

    let source = PrSource {
        project_id: project.id,
        installation_id: 100,
        repository_id: 500,
        repository: "hardimpactdev/orbit".to_owned(),
        state: SourceState::Current,
        retry_after: None,
        last_reconciled_at: Some(now),
        degraded_reason: None,
        updated_at: now,
    };
    let identity = format!("github.com/{}", source.repository);
    assert!(store::upsert_source(&source, &identity).await.unwrap());

    let pr1 = sample_pr(
        project.id,
        500,
        "hardimpactdev/orbit",
        10,
        PullRequestState::Open,
        "2026-12-17T12:00:00Z",
        SHA_A,
    );
    let pr2 = sample_pr(
        project.id,
        500,
        "hardimpactdev/orbit",
        11,
        PullRequestState::Open,
        "2026-12-17T13:00:00Z",
        SHA_B,
    );
    let pr3 = sample_pr(
        project.id,
        500,
        "hardimpactdev/orbit",
        9,
        PullRequestState::Merged,
        "2026-12-17T14:00:00Z",
        SHA_A,
    );

    assert!(
        store::upsert_pr(&pr1).await.unwrap().is_some(),
        "first insert changes"
    );
    assert!(
        store::upsert_pr(&pr1).await.unwrap().is_none(),
        "identical re-upsert must not report a change"
    );
    assert!(store::upsert_pr(&pr2).await.unwrap().is_some());
    assert!(store::upsert_pr(&pr3).await.unwrap().is_some());

    // Page 1 of open PRs with limit=1
    let (status, body) = call(
        &s,
        Method::GET,
        "/api/v1/pull-requests?state=open&limit=1",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let entries = body["data"]["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["number"], 11);
    assert_eq!(body["data"]["truncated"], true);
    let cursor = body["data"]["nextCursor"].as_str().unwrap();

    // Page 2 using keyset cursor
    let (status, body2) = call(
        &s,
        Method::GET,
        &format!("/api/v1/pull-requests?state=open&limit=1&cursor={cursor}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body2}");
    let entries2 = body2["data"]["entries"].as_array().unwrap();
    assert_eq!(entries2.len(), 1);
    assert_eq!(entries2[0]["number"], 10);
    assert_eq!(body2["data"]["truncated"], false);

    assert_eq!(entries2[0]["checkCounts"], json!({"passed": 3, "total": 3}));

    // Merged filter returns #9
    let (status, merged) = call(&s, Method::GET, "/api/v1/pull-requests?state=merged", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(merged["data"]["entries"].as_array().unwrap().len(), 1);
    assert_eq!(merged["data"]["entries"][0]["number"], 9);

    // Validation refusal on invalid state
    let (status, err) = call(&s, Method::GET, "/api/v1/pull-requests?state=bogus", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(err["error"]["code"], "validation.failed");
}

/// The columns a row had before check counts existed. Without the Tasks extension no entry names a task.
#[laravel::test(app = crate::app::testing)]
async fn a_row_stored_before_check_counts_still_lists(app: Application) {
    let s = state(&app).await;
    let project = seed_project("orbit", "OR", "hardimpactdev/orbit").await;
    for (statement, id) in [
        (
            "INSERT INTO pr_sources (project_id, installation_id, repository_id, repository, state, updated_at)
             VALUES (?1, 100, 500, 'hardimpactdev/orbit', 'current', '2026-12-17 10:00:00+00:00')",
            project.id,
        ),
        (
            "INSERT INTO pull_requests (project_id, repository_id, number, repository, title, url, state, head_branch,
                                        head_sha, base_branch, checks_state, created_at, updated_at, synced_at, row_hash)
             VALUES (?1, 500, 7, 'hardimpactdev/orbit', 'Old', 'https://github.com/hardimpactdev/orbit/pull/7', 'open',
                     'old', 'abc', 'main', 'passing', 't', 't', 't', 'h')",
            project.id,
        ),
    ] {
        crate::db::sql(statement)
            .unwrap()
            .bind(id)
            .statement()
            .await
            .unwrap();
    }
    let (status, body) = call(&s, Method::GET, "/api/v1/pull-requests", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let entry = body["data"]["entries"][0].as_object().unwrap();
    assert_eq!(
        (&entry["number"], &entry["checksState"]),
        (&json!(7), &json!("passing"))
    );
    assert!(!entry.contains_key("checkCounts") && !entry.contains_key("task"));
}

/// The merge queue facts a row holds, from before they existed until the pull request merged. Every read of the list and the
/// lookup is the Hub's own: no GitHub is there to ask.
#[laravel::test(app = crate::app::testing)]
async fn queue_fields_round_trip(app: Application) {
    let s = state(&app).await;
    let _http = client::fake().prevent_stray_requests();
    let repository = "hardimpactdev/orbit";
    let project = seed_project("orbit", "OR", repository).await;
    let now = Utc::now();
    let source = PrSource {
        project_id: project.id,
        installation_id: 100,
        repository_id: 500,
        repository: repository.to_owned(),
        state: SourceState::Current,
        retry_after: None,
        last_reconciled_at: Some(now),
        degraded_reason: None,
        updated_at: now,
    };
    let identity = format!("github.com/{repository}");
    assert!(store::upsert_source(&source, &identity).await.unwrap());
    crate::db::sql(
        "INSERT INTO pull_requests (project_id, repository_id, number, repository, title, url, state, head_branch,
                                    head_sha, base_branch, checks_state, created_at, updated_at, synced_at, row_hash)
         VALUES (?1, 500, 7, 'hardimpactdev/orbit', 'Old', 'https://github.com/hardimpactdev/orbit/pull/7', 'open',
                 'old', 'abc', 'main', 'passing', 't', 't', 't', 'h')",
    )
    .unwrap()
    .bind(project.id)
    .statement()
    .await
    .unwrap();

    // The entry as the list and the lookup show it, which must agree.
    let facts = async || {
        let list = "/api/v1/pull-requests?state=all";
        let (status, mut list) = call(&s, Method::GET, list, None).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let lookup = format!("/api/v1/pull-requests/lookup?repository={repository}&number=7");
        let (status, lookup) = call(&s, Method::GET, &lookup, None).await;
        assert_eq!(status, StatusCode::OK, "{lookup}");
        let entry = list["data"]["entries"][0].take();
        assert_eq!(lookup["data"]["entry"], entry);
        [
            entry.get("isInMergeQueue").cloned(),
            entry.get("mergeQueuePosition").cloned(),
        ]
    };
    assert_eq!(facts().await, [None, None]);

    let read = |state, queue| {
        let mut pr = sample_pr(project.id, 500, repository, 7, state, "t", "abc");
        pr.queue = queue;
        pr
    };
    let queued = |position: i64| [Some(json!(true)), Some(json!(position))];
    let out = || [Some(json!(false)), None];
    for (state, queue, changed, expected) in [
        // A read that could not tell leaves an unknown place unknown.
        (
            PullRequestState::Open,
            MergeQueue::Missing,
            true,
            [None, None],
        ),
        (PullRequestState::Open, MergeQueue::Out, true, out()),
        (
            PullRequestState::Open,
            MergeQueue::Queued(2),
            true,
            queued(2),
        ),
        (
            PullRequestState::Open,
            MergeQueue::Queued(2),
            false,
            queued(2),
        ),
        // The position alone is a change, and a read that could not tell is none.
        (
            PullRequestState::Open,
            MergeQueue::Queued(1),
            true,
            queued(1),
        ),
        (
            PullRequestState::Open,
            MergeQueue::Missing,
            false,
            queued(1),
        ),
        (PullRequestState::Open, MergeQueue::Out, true, out()),
        (
            PullRequestState::Open,
            MergeQueue::Queued(1),
            true,
            queued(1),
        ),
        (PullRequestState::Merged, MergeQueue::Out, true, out()),
    ] {
        let change = store::upsert_pr(&read(state, queue)).await.unwrap();
        assert_eq!(change.is_some(), changed, "{queue:?}");
        assert_eq!(facts().await, expected, "{queue:?}");
        let waits = store::queued_numbers(project.id, Some("main"))
            .await
            .unwrap();
        assert_eq!(waits.len(), usize::from(expected[1].is_some()), "{queue:?}");
    }
    let first = read(PullRequestState::Open, MergeQueue::Queued(2));
    store::upsert_pr(&first).await.unwrap();
    let moved = read(PullRequestState::Open, MergeQueue::Queued(1));
    let change = store::upsert_pr(&moved).await.unwrap();
    assert_eq!(change, Some(Change::Checks));

    // The list says that a place may be old, until a read succeeds or the Project gets another repository.
    let sync = async || {
        let (_, mut body) = call(&s, Method::GET, "/api/v1/pull-requests", None).await;
        body["data"]["sync"].take()
    };
    assert_eq!(sync().await["degraded"], false);
    let refused = Some("Not granted.");
    for (error, new) in [(refused, true), (refused, false), (None, true)] {
        let recorded = store::set_merge_queue_error(project.id, error, None).await;
        assert_eq!(recorded.unwrap(), new);
        let identity = format!("github.com/{repository}");
        assert!(store::upsert_source(&source, &identity).await.unwrap());
        let sync = sync().await;
        assert_eq!(sync["degraded"], error.is_some(), "{sync}");
        let notice = sync["notice"].as_str().unwrap_or_default();
        assert_eq!(notice.contains("Not granted."), error.is_some(), "{sync}");
    }
    store::set_merge_queue_error(project.id, refused, None)
        .await
        .unwrap();
    let retargeted = PrSource {
        repository_id: 501,
        ..source
    };
    let identity = format!("github.com/{repository}");
    assert!(store::upsert_source(&retargeted, &identity).await.unwrap());
    assert_eq!(sync().await["degraded"], false);
}

#[laravel::test(app = crate::app::testing)]
async fn uninstall_purge_and_head_sha_resolution_work(app: Application) {
    let _s = state(&app).await;
    let project = seed_project("client-app", "CA", "client/app").await;
    let now = Utc::now();

    let source = PrSource {
        project_id: project.id,
        installation_id: 777,
        repository_id: 901,
        repository: "client/app".to_owned(),
        state: SourceState::Current,
        retry_after: None,
        last_reconciled_at: Some(now),
        degraded_reason: None,
        updated_at: now,
    };
    let identity = format!("github.com/{}", source.repository);
    assert!(store::upsert_source(&source, &identity).await.unwrap());
    let pr = sample_pr(
        project.id,
        901,
        "client/app",
        42,
        PullRequestState::Open,
        "2026-12-17T12:00:00Z",
        SHA_A,
    );
    store::upsert_pr(&pr).await.unwrap();

    // head_sha index finds #42
    assert_eq!(
        store::find_numbers_by_head_sha(901, SHA_A).await.unwrap(),
        vec![42]
    );

    // Purge when installation 777 is removed (SQLite counts both pr_sources + cascaded pull_requests rows).
    let observer = app.resolve::<PrObserver>().await;
    let removed = observer.purge_inactive_installations(&[100]).await.unwrap();
    assert!(removed >= 1);
    assert!(store::list_sources().await.unwrap().is_empty());
    assert!(
        store::find_by_repository_and_number("client/app", 42)
            .await
            .unwrap()
            .is_none(),
        "uninstalled client PR must be purged immediately"
    );
}

/// GitHub's mint answer: a token with exactly the permissions the request asked for.
fn minted(req: &Request, token: &str) -> FakeResponse {
    let body: Value = serde_json::from_slice(req.body()).unwrap_or(Value::Null);
    FakeResponse::default().status(201).json(json!({
        "token": token,
        "expires_at": (Utc::now() + TimeDelta::minutes(59)).to_rfc3339(),
        "permissions": body["permissions"],
    }))
}

/// GitHub answering installation, token, GraphQL and diff reads for `hardimpactdev/orbit#383`,
/// whose head is `SHA_A` and base is `SHA_B`.
fn mock_github_pr_383() -> impl Sized {
    client::fake()
        .with(
            "api.github.com/repos/hardimpactdev/orbit/installation",
            json!({"id": 42}),
        )
        .with(
            "api.github.com/app/installations/42/access_tokens",
            |req: &Request| minted(req, "ghs_test_token"),
        )
        .with(
            "api.github.com/graphql",
            |req: &Request| {
                let body: Value = serde_json::from_slice(req.body()).unwrap_or(Value::Null);
                let op = body["operationName"].as_str().unwrap_or("");
                if op == "OrbitInstallationPrSummary" {
                    let payload: Value = serde_json::from_str(&format!(
                        r#"{{"data":{{"repository":{{"databaseId":500,"nameWithOwner":"hardimpactdev/orbit","pullRequest":{{"id":"PR_383","number":383,"title":"Fix Conn Server merge batch","url":"https://github.com/hardimpactdev/orbit/pull/383","state":"OPEN","isDraft":false,"headRefName":"fix/batch","headRefOid":"{SHA_A}","baseRefName":"main","baseRefOid":"{SHA_B}","createdAt":"2026-12-17T10:00:00Z","updatedAt":"2026-12-17T12:00:00Z","closedAt":null,"mergedAt":null,"additions":20,"deletions":5,"changedFiles":3,"mergeable":"MERGEABLE","reviewDecision":"APPROVED","isInMergeQueue":false,"mergeQueueEntry":null,"comments":{{"totalCount":2}},"author":{{"__typename":"User","login":"nckrtl","name":"Nick","avatarUrl":null}},"labels":{{"nodes":[]}},"reviewRequests":{{"nodes":[]}},"latestReviews":{{"nodes":[]}},"commits":{{"nodes":[{{"commit":{{"oid":"{SHA_A}","statusCheckRollup":{{"state":"SUCCESS"}}}}}}]}}}}}}}}}}"#
                    ))
                    .unwrap();
                    return FakeResponse::default().json(payload);
                }
                if op == "OrbitInstallationPrDetail" {
                    let payload: Value = serde_json::from_str(&format!(
                        r#"{{"data":{{"repository":{{"databaseId":500,"nameWithOwner":"hardimpactdev/orbit","mergeCommitAllowed":true,"squashMergeAllowed":true,"rebaseMergeAllowed":false,"autoMergeAllowed":true,"pullRequest":{{"id":"PR_383","number":383,"title":"Fix Conn Server merge batch","body":"Body text","url":"https://github.com/hardimpactdev/orbit/pull/383","state":"OPEN","isDraft":false,"headRefName":"fix/batch","headRefOid":"{SHA_A}","baseRefName":"main","baseRefOid":"{SHA_B}","createdAt":"2026-12-17T10:00:00Z","updatedAt":"2026-12-17T12:00:00Z","closedAt":null,"mergedAt":null,"additions":20,"deletions":5,"changedFiles":3,"mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","reviewDecision":"APPROVED","isInMergeQueue":false,"mergeQueueEntry":null,"isCrossRepository":false,"autoMergeRequest":null,"author":{{"__typename":"User","login":"nckrtl","name":"Nick","avatarUrl":null}},"labels":{{"nodes":[]}},"reviewRequests":{{"nodes":[]}},"latestReviews":{{"nodes":[]}},"commits":{{"nodes":[{{"commit":{{"oid":"{SHA_A}","statusCheckRollup":{{"state":"SUCCESS","contexts":{{"pageInfo":{{"hasNextPage":false,"endCursor":null}},"nodes":[{{"__typename":"CheckRun","name":"ci","status":"COMPLETED","conclusion":"SUCCESS","detailsUrl":"https://github.com/check/1","startedAt":"2026-12-17T10:00:00Z","completedAt":"2026-12-17T10:01:00Z","isRequired":true}}]}}}}}}}}]}}}}}}}}}}"#
                    ))
                    .unwrap();
                    return FakeResponse::default().json(payload);
                }
                if op == "OrbitInstallationPrActivity" {
                    let payload: Value = serde_json::from_str(
                        r#"{"data":{"repository":{"pullRequest":{"author":{"__typename":"User","login":"nckrtl"},"comments":{"nodes":[]},"reviews":{"nodes":[]},"reviewThreads":{"nodes":[]},"commits":{"nodes":[]}}}}}"#,
                    )
                    .unwrap();
                    return FakeResponse::default().json(payload);
                }
                FakeResponse::default().status(404)
            },
        )
        .with(
            "api.github.com/repos/hardimpactdev/orbit/pulls/383",
            FakeResponse::default().body(
                "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new\n",
            ),
        )
        .prevent_stray_requests()
}

#[laravel::test(app = crate::app::testing)]
async fn pull_requests_detail_includes_base_sha(app: Application) {
    let s = state(&app).await;
    store_app_with_secret(TEST_KEY, Some("whsec-test")).await;
    seed_project("orbit", "OR", "hardimpactdev/orbit").await;
    let _http = mock_github_pr_383();

    let (status, detail) = call(
        &s,
        Method::GET,
        "/api/v1/pull-requests/orbit/383?view=detail",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "detail: {detail}");
    // The exact revision pair a native Code handoff needs, both from GitHub, never derived.
    assert_eq!(detail["data"]["data"]["headSha"], SHA_A);
    assert_eq!(detail["data"]["data"]["baseSha"], SHA_B);
}

#[laravel::test(app = crate::app::testing)]
async fn lookup_detail_activity_diff_and_refresh_work_against_mock_github(app: Application) {
    let s = state(&app).await;
    store_app_with_secret(TEST_KEY, Some("whsec-test")).await;
    let project = seed_project("orbit", "OR", "hardimpactdev/orbit").await;

    let _http = mock_github_pr_383();

    // Direct lookup resolves on-demand & persists into projection
    let (status, lookup) = call(
        &s,
        Method::GET,
        "/api/v1/pull-requests/lookup?repository=hardimpactdev/orbit&number=383",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "lookup: {lookup}");
    assert_eq!(lookup["data"]["entry"]["number"], 383);
    assert_eq!(lookup["data"]["entry"]["projectSlug"], project.slug);

    // Detail view
    let (status, detail) = call(
        &s,
        Method::GET,
        "/api/v1/pull-requests/orbit/383?view=detail",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "detail: {detail}");
    let detail_data = &detail["data"]["data"];
    assert!(
        detail_data.get("summary").is_none(),
        "detail payload must be flat, not wrapped in `summary`: {detail_data}"
    );
    assert_eq!(detail_data["provider"], "github");
    assert_eq!(detail_data["projectId"], project.id.to_string());
    assert_eq!(detail_data["projectTitle"], project.name);
    assert_eq!(detail_data["repository"], "hardimpactdev/orbit");
    assert_eq!(detail_data["number"], 383);
    assert_eq!(detail_data["title"], "Fix Conn Server merge batch");
    assert_eq!(detail_data["state"], "open");
    assert_eq!(detail_data["isDraft"], false);
    assert_eq!(
        detail_data["mergeCapabilities"],
        json!({"merge": true, "squash": true, "rebase": false})
    );
    assert!(detail_data["capabilities"].is_object());
    assert!(detail_data["viewerPermissions"].is_object());
    assert_eq!(detail_data["checks"][0]["status"], "success");

    // Activity view
    let (status, activity) = call(
        &s,
        Method::GET,
        "/api/v1/pull-requests/orbit/383?view=activity",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "activity: {activity}");
    let activity_data = &activity["data"]["data"];
    assert_eq!(activity_data["author"]["login"], "nckrtl");
    assert!(activity_data["comments"].is_array());
    assert_eq!(activity_data["commentCount"], 0);
    assert_eq!(activity_data["commentsTruncated"], false);
    assert_eq!(activity_data["reviewThreadsTruncated"], false);
    assert!(activity_data["reviewThreads"].is_array());
    assert!(activity_data["commits"].is_array());

    // Diff view
    let (status, diff) = call(
        &s,
        Method::GET,
        "/api/v1/pull-requests/orbit/383?view=diff",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "diff: {diff}");
    assert!(
        diff["data"]["data"]["patch"]
            .as_str()
            .unwrap()
            .contains("diff --git a/a.rs b/a.rs")
    );

    // Refresh endpoint queues observer
    let (status, refreshed) = call(
        &s,
        Method::POST,
        "/api/v1/pull-requests/refresh",
        Some(json!({"project": "orbit", "number": 383})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "refresh: {refreshed}");
    assert_eq!(refreshed["data"]["queued"], true);

    // Observer drains cleanly
    let observer = app.resolve::<PrObserver>().await;
    let read_cache = app.resolve::<ReadCache>().await;
    let _ = observer
        .drain_once(s.github_api.as_ref(), &read_cache)
        .await;
}

#[laravel::test(app = crate::app::testing)]
async fn oauth_pkce_state_node_grants_and_pr_write_guards_work(app: Application) {
    use crate::db::github_auth;
    use crate::github::pull_requests::writes;
    use crate::github::user_auth::{
        OAUTH_CALLBACK_URL, hash_state, pkce_s256_challenge, verify_user_token,
    };

    let s = state(&app).await;
    let project = seed_project("orbit", "OR", "hardimpactdev/orbit").await;
    let now = Utc::now();

    // 1. PKCE S256 & single-use state hash
    let challenge = pkce_s256_challenge("test-verifier-12345");
    assert!(!challenge.is_empty());
    let state_hash = hash_state("random-state-token");
    orbit_hub_core::testing::ensure_node("mac").await;
    let mac = crate::db::node_ids::require("mac")
        .await
        .expect("the caller");
    github_auth::insert_oauth_state(
        &state_hash,
        7,
        mac,
        "test-verifier-12345",
        OAUTH_CALLBACK_URL,
        now + TimeDelta::minutes(10),
        now,
    )
    .await
    .expect("insert oauth state");
    let first = github_auth::take_oauth_state(&state_hash, now)
        .await
        .expect("take state")
        .expect("present once");
    assert_eq!(first.profile_id, 7);
    assert_eq!(first.caller, Some(mac));
    assert_eq!(first.pkce_verifier.as_str(), "test-verifier-12345");
    assert_eq!(first.redirect_uri, OAUTH_CALLBACK_URL);
    assert!(
        github_auth::take_oauth_state(&state_hash, now)
            .await
            .expect("second take")
            .is_none(),
        "OAuth state must be strictly single-use"
    );

    // 2. App OAuth config, user token revocation, and per-project pr_actor
    github_auth::set_app_oauth("Iv1.testclient", "secret-value-12345", now)
        .await
        .expect("set app oauth");
    let cfg = github_auth::get_app_oauth()
        .await
        .expect("get app oauth")
        .expect("configured");
    assert_eq!(cfg.client_id, "Iv1.testclient");
    assert_eq!(cfg.client_secret.as_str(), "secret-value-12345");

    github_auth::upsert_user_token(&github_auth::NewUserToken {
        profile_id: 7,
        github_login: "nckrtl",
        github_user_id: 4242,
        avatar_url: Some("https://avatars.githubusercontent.com/u/4242"),
        access_token: "ghu_live_token_1",
        access_token_expires_at: Some(now + TimeDelta::hours(8)),
        refresh_token: Some("ghr_refresh_1"),
        refresh_token_expires_at: Some(now + TimeDelta::days(180)),
        expected_generation: None,
        now,
    })
    .await
    .expect("upsert user token");
    assert_eq!(
        github_auth::delete_user_token_by_github_user_id(4242)
            .await
            .expect("revoke by github_user_id"),
        1
    );
    assert!(github_auth::get_user_token(7).await.unwrap().is_none());

    // 3. Per-project pr_actor toggle
    assert_eq!(
        projects::project_pr_actor(project.id).await.unwrap(),
        "github_app"
    );
    projects::set_project_pr_actor(project.id, "personal", now)
        .await
        .expect("set pr_actor");
    assert_eq!(
        projects::project_pr_actor(project.id).await.unwrap(),
        "personal"
    );

    // 4. Mock GitHub write verification: expected_head conflict + cross-PR thread IDOR guard + comment
    let _http = client::fake()
        .with(
            "api.github.com/user",
            json!({ "login": "nckrtl", "id": 4242, "avatar_url": "https://avatars.githubusercontent.com/u/4242" }),
        )
        .with(
            "api.github.com/repos/hardimpactdev/orbit/issues/383/comments",
            FakeResponse::default()
                .status(201)
                .json(json!({ "id": 99, "body": "LGTM" })),
        )
        .with("api.github.com/graphql", |req: &Request| {
            let body: Value = serde_json::from_slice(req.body()).unwrap_or(Value::Null);
            let q = body["query"].as_str().unwrap_or("");
            if q.contains("OrbitPrId") {
                return FakeResponse::default().json(json!({
                    "data": { "repository": { "pullRequest": { "id": "PR_383", "headRefOid": SHA_A, "headRefName": "feat/x" } } }
                }));
            }
            if q.contains("OrbitVerifyThread") {
                // Return a thread belonging to a DIFFERENT PR (#999) to prove ownership guard rejects it!
                return FakeResponse::default().json(json!({
                    "data": { "node": { "pullRequest": { "number": 999, "repository": { "nameWithOwner": "hardimpactdev/orbit" } } } }
                }));
            }
            FakeResponse::default().status(404)
        })
        .prevent_stray_requests();

    let ident = verify_user_token(s.github_api.as_ref(), "ghp_valid_personal_token")
        .await
        .expect("verify user");
    assert_eq!(ident.login, "nckrtl");

    let repo = crate::github::Repository::parse("hardimpactdev/orbit").unwrap();
    let comment_res = writes::add_pr_comment(
        s.github_api.as_ref(),
        "ghp_valid_personal_token",
        &repo,
        383,
        "LGTM",
    )
    .await
    .expect("comment posted");
    assert_eq!(comment_res["id"], 99);

    // Orbit's own repository refuses every direct merge, so another one shows the stale head.
    let conflict = writes::run_pr_action(
        s.github_api.as_ref(),
        "ghp_valid_personal_token",
        &crate::github::Repository::parse("acme/shop").unwrap(),
        383,
        "merge",
        Some("squash"),
        Some(SHA_B),
    )
    .await;
    assert!(
        matches!(conflict, Err(writes::PrWriteError::Conflict(_))),
        "stale expected_head must return Conflict: {conflict:?}"
    );

    let cross_pr = writes::resolve_review_thread(
        s.github_api.as_ref(),
        "ghp_valid_personal_token",
        &repo,
        383,
        "PRRT_wrong_pr",
        true,
    )
    .await;
    assert!(
        matches!(cross_pr, Err(writes::PrWriteError::Forbidden(_))),
        "cross-PR review thread must return Forbidden: {cross_pr:?}"
    );
}

/// The Project does not exist and no GitHub request is faked, so a check that ran before the grant check would answer
/// another code.
#[laravel::test(app = crate::app::testing)]
async fn every_write_refuses_a_device_without_the_grant_before_it_reads_anything(app: Application) {
    let s = state(&app).await;
    let _http = client::fake().prevent_stray_requests();
    for (suffix, body) in [
        ("actions", json!({"action": "ready_for_review"})),
        ("comment", json!({"body": "hello"})),
        ("review", json!({"verdict": "COMMENT", "body": "hello"})),
        ("reply", json!({"threadId": "PRRT_1", "body": "hello"})),
        (
            "resolution",
            json!({"threadId": "PRRT_1", "resolved": true}),
        ),
        (
            "reaction",
            json!({"subjectId": "IC_1", "content": "THUMBS_UP", "reacted": true}),
        ),
        ("edit", json!({"title": "Updated"})),
    ] {
        let uri = format!("/api/v1/pull-requests/missing-project/1/{suffix}");
        let (status, res) = call(&s, Method::POST, &uri, Some(body)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{suffix}: {res}");
        assert_eq!(res["error"]["code"], "github.write_denied", "{suffix}");
    }
    assert_eq!(crate::api::tests::operation_count().await, 0);
}

/// Minimal in-memory `tracing::Subscriber` that captures formatted event fields for leakage tests.
#[derive(Clone, Default)]
pub(crate) struct CaptureLogs {
    lines: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl CaptureLogs {
    pub(crate) fn snapshot(&self) -> String {
        self.lines.lock().expect("capture logs lock").join("\n")
    }
}

struct LineVisitor(Vec<String>);

impl tracing::field::Visit for LineVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push(format!("{}={value:?}", field.name()));
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.push(format!("{}={value}", field.name()));
    }
}

impl tracing::Subscriber for CaptureLogs {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = LineVisitor(Vec::new());
        event.record(&mut visitor);
        self.lines
            .lock()
            .expect("capture logs lock")
            .push(visitor.0.join(" "));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

#[laravel::test(app = crate::app::testing)]
async fn fork_delete_branch_refuses_without_calling_github_delete(app: Application) {
    use crate::github::pull_requests::writes;

    let s = state(&app).await;
    let repo = crate::github::Repository::parse("hardimpactdev/orbit").unwrap();

    // Only mock GraphQL `OrbitPrId`; NO DELETE route is registered, and `prevent_stray_requests`
    // ensures any attempt to call GitHub DELETE fails the test immediately.
    let _http = client::fake()
        .with("api.github.com/graphql", |_req: &Request| {
            FakeResponse::default().json(json!({
                "data": {
                    "repository": {
                        "nameWithOwner": "hardimpactdev/orbit",
                        "pullRequest": {
                            "id": "PR_FORK_801",
                            "headRefOid": SHA_A,
                            "headRefName": "release",
                            "isCrossRepository": true,
                            "headRepository": { "nameWithOwner": "contributor/orbit" }
                        }
                    }
                }
            }))
        })
        .prevent_stray_requests();

    let err = writes::run_pr_action(
        s.github_api.as_ref(),
        "ghp_valid_personal_token",
        &repo,
        801,
        "delete-branch",
        None,
        None,
    )
    .await;
    assert!(
        matches!(err, Err(writes::PrWriteError::Forbidden(_))),
        "fork PR delete-branch must return Forbidden without calling GitHub DELETE: {err:?}"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn graphql_errors_redact_credentials_in_logs_and_502_responses(app: Application) {
    use tracing::instrument::WithSubscriber;

    use crate::github::pull_requests::writes;

    let s = state(&app).await;
    store_app_with_secret(TEST_KEY, Some("whsec-test")).await;
    seed_project("orbit", "OR", "hardimpactdev/orbit").await;

    let leaked_ghs = "ghs_FakeUpstreamSecretToken1234567890";
    let leaked_ghp = "ghp_AnotherUpstreamToken9876543210ab";
    let leaked_gho = "gho_OverlaySecretToken1234567890abcd";

    let _http = client::fake()
        .with(
            "api.github.com/repos/hardimpactdev/orbit/installation",
            json!({"id": 42}),
        )
        .with(
            "api.github.com/app/installations/42/access_tokens",
            move |req: &Request| minted(req, leaked_ghs),
        )
        .with("api.github.com/graphql", move |req: &Request| {
            let body: Value = serde_json::from_slice(req.body()).unwrap_or(Value::Null);
            let q = body["query"].as_str().unwrap_or("");
            if q.contains("OrbitUserPrViewerOverlay") {
                return FakeResponse::default().json(json!({
                    "errors": [
                        {
                            "message": format!(
                                "Overlay rejected for {leaked_gho}: {}",
                                "z".repeat(400)
                            )
                        }
                    ]
                }));
            }
            FakeResponse::default().json(json!({
                "errors": [
                    { "message": format!("Field 'name' doesn't exist on type 'Actor' using {leaked_ghs}") },
                    { "message": format!("Conflict with token {leaked_ghp}") }
                ]
            }))
        })
        .prevent_stray_requests();

    // With only one registered dispatch, tracing caches interest from whichever thread
    // first hits the warning. A parallel resolver test can then disable it for this test.
    // Keep both interests registered so tracing checks the subscriber on each request.
    let _silent = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
    let logs = CaptureLogs::default();
    let (status, body) = call(
        &s,
        Method::GET,
        "/api/v1/pull-requests/orbit/383?view=detail",
        None,
    )
    .with_subscriber(logs.clone())
    .await;

    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(body["error"]["code"], "github.unavailable");
    let message = body["error"]["message"].as_str().unwrap_or("");
    assert!(
        message.contains("Field 'name' doesn't exist on type 'Actor'"),
        "expected safe schema diagnostic in 502 message"
    );
    assert!(
        message.contains("[REDACTED]"),
        "expected redaction marker in 502 message"
    );
    assert!(
        !message.contains(leaked_ghs) && !message.contains(leaked_ghp),
        "502 body must never leak credentials"
    );

    // Also exercise overlay error logging with a secret inside an oversized upstream error.
    let repo = crate::github::Repository::parse("hardimpactdev/orbit").unwrap();
    let mut detail = json!({ "state": "open", "isDraft": false });
    let viewer = writes::ViewerRead {
        cache: &DetailCache::default(),
        api: s.github_api.as_ref(),
        token: leaked_gho,
        project_id: 1,
        repository: &repo,
        number: 383,
    };
    writes::apply_viewer_overlay(&viewer, &mut detail)
        .with_subscriber(logs.clone())
        .await
        .unwrap();

    let captured = logs.snapshot();
    assert!(
        captured.contains("Field 'name' doesn't exist on type 'Actor'"),
        "expected schema diagnostic in logs"
    );
    assert!(
        !captured.contains(leaked_ghs)
            && !captured.contains(leaked_ghp)
            && !captured.contains(leaked_gho),
        "tracing logs must never leak credentials"
    );
    assert!(
        captured.contains("Overlay rejected for [REDACTED]:"),
        "expected redacted overlay warning in logs"
    );
    assert!(
        !captured.contains(&"z".repeat(300)),
        "overlay warning log must be bounded"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn graphql_resolver_errors_distinguish_502_404_and_usable_partial_data(app: Application) {
    let s = state(&app).await;
    store_app_with_secret(TEST_KEY, Some("whsec-test")).await;
    seed_project("orbit", "OR", "hardimpactdev/orbit").await;

    let _http = client::fake()
        .with(
            "api.github.com/repos/hardimpactdev/orbit/installation",
            json!({"id": 42}),
        )
        .with(
            "api.github.com/app/installations/42/access_tokens",
            |req: &Request| minted(req, "ghs_test_token_1234567890abcdef"),
        )
        .with("api.github.com/graphql", |req: &Request| {
            let body: Value = serde_json::from_slice(req.body()).unwrap_or(Value::Null);
            let number = body.pointer("/variables/number").and_then(Value::as_i64);
            match number {
                // Case 1: non-NOT_FOUND error with data.repository == null -> 502.
                Some(901) => FakeResponse::default().json(json!({
                    "data": { "repository": null },
                    "errors": [{ "type": "INTERNAL", "message": "Upstream repository resolver failed" }]
                })),
                // Case 2: non-NOT_FOUND error with data.repository.pullRequest == null -> 502.
                Some(902) => FakeResponse::default().json(json!({
                    "data": { "repository": { "pullRequest": null } },
                    "errors": [{ "type": "SERVICE_UNAVAILABLE", "message": "Pull request backend timed out" }]
                })),
                // Case 3: genuine NOT_FOUND error -> 404.
                Some(903) => FakeResponse::default().json(json!({
                    "data": { "repository": { "pullRequest": null } },
                    "errors": [{ "type": "NOT_FOUND", "message": "Could not resolve to a PullRequest with the number of 903." }]
                })),
                // Case 4: non-fatal partial error with usable non-null pullRequest -> 200.
                Some(904) => {
                    let payload: Value = serde_json::from_str(&format!(
                        r#"{{"data":{{"repository":{{"databaseId":500,"nameWithOwner":"hardimpactdev/orbit","mergeCommitAllowed":true,"squashMergeAllowed":true,"rebaseMergeAllowed":false,"autoMergeAllowed":false,"pullRequest":{{"id":"PR_904","number":904,"title":"Partial PR still loads","body":"Body","url":"https://github.com/hardimpactdev/orbit/pull/904","state":"OPEN","isDraft":false,"headRefName":"feat/partial","headRefOid":"{SHA_A}","baseRefName":"main","baseRefOid":"{SHA_B}","createdAt":"2026-12-17T10:00:00Z","updatedAt":"2026-12-17T12:00:00Z","closedAt":null,"mergedAt":null,"additions":1,"deletions":0,"changedFiles":1,"mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","reviewDecision":null,"isInMergeQueue":false,"mergeQueueEntry":null,"isCrossRepository":false,"autoMergeRequest":null,"author":{{"__typename":"User","login":"nckrtl","avatarUrl":null}},"labels":{{"nodes":[]}},"reviewRequests":{{"nodes":[]}},"latestReviews":{{"nodes":[]}},"commits":{{"nodes":[]}}}}}}}},"errors":[{{"type":"FORBIDDEN","message":"Resource protected by organization SAML enforcement"}}]}}"#
                    ))
                    .unwrap();
                    FakeResponse::default().json(payload)
                }
                _ => FakeResponse::default().status(404),
            }
        })
        .prevent_stray_requests();

    // Case 1: repository == null with non-NOT_FOUND error -> 502.
    let (status, body) = call(
        &s,
        Method::GET,
        "/api/v1/pull-requests/orbit/901?view=detail",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "case 1: {body}");
    assert_eq!(body["error"]["code"], "github.unavailable");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("Upstream repository resolver failed"),
        "case 1 message: {body}"
    );

    // Case 2: pullRequest == null with non-NOT_FOUND error -> 502.
    let (status, body) = call(
        &s,
        Method::GET,
        "/api/v1/pull-requests/orbit/902?view=detail",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "case 2: {body}");
    assert_eq!(body["error"]["code"], "github.unavailable");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("Pull request backend timed out"),
        "case 2 message: {body}"
    );

    // Case 3: genuine NOT_FOUND -> 404.
    let (status, body) = call(
        &s,
        Method::GET,
        "/api/v1/pull-requests/orbit/903?view=detail",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "case 3: {body}");
    assert_eq!(body["error"]["code"], "not_found");

    // Case 4: non-fatal partial error alongside non-null pullRequest -> 200.
    let (status, body) = call(
        &s,
        Method::GET,
        "/api/v1/pull-requests/orbit/904?view=detail",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "case 4: {body}");
    assert_eq!(body["data"]["data"]["title"], "Partial PR still loads");
}
