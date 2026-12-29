//! Every pull request write, refresh and view option over its HTTP route, against the shared fake GitHub.

use std::time::Duration;

use axum::http::{Method, StatusCode};
use chrono::TimeDelta;
use laravel::Application;
use orbit_hub_test_support::github::{
    BASE_SHA, COMMIT_SHA, FORK_PULL, GitHub, HEAD_SHA, INSTALLATION_TOKEN, PARENT_SHA,
    PERSONAL_TOKEN, PULL, REPOSITORY, SECOND_PERSONAL_TOKEN, THREAD, assert_no_secret, grant_write,
    project, save_personal_token,
};
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, operation_count, state};
use crate::app::OBSERVER_NOW;
use crate::db::pull_requests::Change;
use crate::github::pull_requests::observe::{HINT_WINDOW, PrObserver};
use crate::github::read_cache::ReadCache;

/// Posts to `path` below `/pull-requests/`. No answer may hold a credential.
async fn post(s: &TestState, path: &str, body: Value) -> (StatusCode, Value) {
    let uri = format!("/api/v1/pull-requests/{path}");
    let (status, res) = call(s, Method::POST, &uri, Some(body)).await;
    assert_no_secret(&res.to_string());
    (status, res)
}

/// Posts a write that succeeds and returns its `data`.
async fn write(s: &TestState, operation: &str, body: Value) -> Value {
    let (status, mut res) = post(s, &format!("shop/{PULL}/{operation}"), body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{operation} {body}: {res}");
    res["data"].take()
}

/// What GitHub got since the last call, all of it with the caller's own token.
#[track_caller]
fn sent_by_user(github: &GitHub) -> Vec<(String, Value)> {
    github
        .sent()
        .into_iter()
        .map(|sent| {
            assert_eq!(sent.bearer, PERSONAL_TOKEN, "{}", sent.call);
            (sent.call, sent.body)
        })
        .collect()
}

/// The read that resolves a pull request's node ID, head and branch.
fn pr_id(number: i64) -> (String, Value) {
    (
        "OrbitPrId".into(),
        json!({"owner": "acme", "name": "shop", "number": number}),
    )
}

fn rest(method: &str, path: &str) -> String {
    format!("{method} /repos/{REPOSITORY}/{path}")
}

/// Runs the queued observer work.
async fn drain(app: &Application, s: &TestState) {
    let observer = app.resolve::<PrObserver>().await;
    let cache = app.resolve::<ReadCache>().await;
    observer.drain_once(s.github_api.as_ref(), &cache).await;
}

/// Drains the refresh a write queued and returns the stored entry.
async fn refreshed(app: &Application, s: &TestState, github: &GitHub) -> Value {
    drain(app, s).await;
    let reads = github.sent();
    let read = reads.last().expect("the write queued a refresh");
    assert_eq!(read.call, "OrbitInstallationPrSummary");
    assert_eq!(read.bearer, INSTALLATION_TOKEN);
    assert_eq!(read.body["number"], PULL);
    let (_, mut res) = call(s, Method::GET, "/api/v1/pull-requests?state=all", None).await;
    res["data"]["entries"][0].take()
}

#[laravel::test(app = crate::app::testing)]
async fn every_action_reaches_github_and_refreshes_the_stored_pull_request(app: Application) {
    let s = state(&app).await;
    let github = GitHub::writable().await;
    let merge = |method: &str| {
        (
            rest("PUT", "pulls/12/merge"),
            json!({"merge_method": method, "sha": HEAD_SHA}),
        )
    };
    let patch = |state: &str| (rest("PATCH", "pulls/12"), json!({"state": state}));
    let by_id = |name: &str| (name.to_owned(), json!({"id": "PR_12"}));
    for (body, expected, listed) in [
        (
            json!({"action": "draft"}),
            by_id("OrbitPrDraft"),
            ("open", true),
        ),
        (
            json!({"action": " ready "}),
            by_id("OrbitPrReady"),
            ("open", false),
        ),
        (
            json!({"action": "close"}),
            patch("closed"),
            ("closed", false),
        ),
        (json!({"action": "reopen"}), patch("open"), ("open", false)),
        (
            json!({"action": "update-branch", "expectedHead": HEAD_SHA}),
            (
                rest("PUT", "pulls/12/update-branch"),
                json!({"expected_head_sha": HEAD_SHA}),
            ),
            ("open", false),
        ),
        (
            json!({"action": "merge", "mergeMethod": "merge"}),
            merge("merge"),
            ("merged", false),
        ),
        (
            json!({"action": "merge", "mergeMethod": "rebase", "expectedHead": HEAD_SHA}),
            merge("rebase"),
            ("merged", false),
        ),
        (
            json!({"action": "merge", "mergeMethod": "squash"}),
            merge("squash"),
            ("merged", false),
        ),
        // Without a method the Hub squashes.
        (
            json!({"action": "merge"}),
            merge("squash"),
            ("merged", false),
        ),
        (
            json!({"action": "delete-branch"}),
            (rest("DELETE", "git/refs/heads/feat/cart"), Value::Null),
            ("merged", false),
        ),
    ] {
        let data = write(&s, "actions", body.clone()).await;
        assert_eq!(
            sent_by_user(&github),
            [pr_id(PULL), expected],
            "{body} sent something else"
        );
        if body["action"] == "delete-branch" {
            assert_eq!(data, json!({"deleted": true, "branch": "feat/cart"}));
        }
        let entry = refreshed(&app, &s, &github).await;
        assert_eq!(
            (&entry["state"], &entry["isDraft"]),
            (&json!(listed.0), &json!(listed.1)),
            "{body}: {entry}"
        );
    }
    assert_eq!(operation_count().await, 0);
}

#[laravel::test(app = crate::app::testing)]
async fn a_refused_action_never_reaches_a_github_write(app: Application) {
    let s = state(&app).await;
    let github = GitHub::writable().await;
    let stale = json!({"action": "merge", "expectedHead": BASE_SHA});
    let stale_update = json!({"action": "update-branch", "expectedHead": BASE_SHA});
    for (path, body, status, code, looked_up) in [
        (
            "shop/12",
            json!({"action": "merge", "mergeMethod": "octopus"}),
            422,
            "validation.failed",
            Some(PULL),
        ),
        (
            "shop/12",
            json!({"action": "approve"}),
            422,
            "validation.failed",
            Some(PULL),
        ),
        ("shop/12", stale, 409, "github.conflict", Some(PULL)),
        ("shop/12", stale_update, 409, "github.conflict", Some(PULL)),
        // The fork's branch name also exists in this repository, so a delete would hit the wrong branch.
        (
            "shop/13",
            json!({"action": "delete-branch"}),
            403,
            "github.forbidden",
            Some(FORK_PULL),
        ),
        (
            "shop/404",
            json!({"action": "close"}),
            404,
            "not_found",
            Some(404),
        ),
        (
            "shop/0",
            json!({"action": "close"}),
            422,
            "validation.failed",
            None,
        ),
        (
            "missing/12",
            json!({"action": "close"}),
            404,
            "not_found",
            None,
        ),
    ] {
        let (got, res) = post(&s, &format!("{path}/actions"), body.clone()).await;
        assert_eq!(got.as_u16(), status, "{path} {body}: {res}");
        assert_eq!(res["error"]["code"], code, "{path} {body}: {res}");
        let expected: Vec<_> = looked_up.map(pr_id).into_iter().collect();
        assert_eq!(sent_by_user(&github), expected, "{path} {body}");
    }
}

/// Orbit's own repository merges only through its merge queue: the action never writes, whatever it asks for.
#[laravel::test(app = crate::app::testing)]
async fn orbit_refuses_direct_action(app: Application) {
    let s = state(&app).await;
    let github = GitHub::writable().await;
    project("orbit", "OR", "HardImpactDev/Orbit", "github_app").await;
    let refused = async |path: &str, body: &Value| {
        let (status, res) = post(&s, path, body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{path} {body}: {res}");
        assert_eq!(res["error"]["code"], "pull_request.merge_queue_required");
        let message = res["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("merge queue of main") && message.contains("administrator"),
            "{message}"
        );
    };
    let merges = [
        json!({"action": "merge"}),
        json!({"action": " merge "}),
        json!({"action": "merge", "mergeMethod": "merge", "expectedHead": HEAD_SHA}),
        json!({"action": "merge", "mergeMethod": "rebase"}),
        json!({"action": "merge", "mergeMethod": "squash", "expectedHead": BASE_SHA}),
    ];
    for body in &merges {
        refused("orbit/12/actions", body).await;
        assert_eq!(github.sent(), [], "{body}");
    }
    // The other actions still work there.
    let (status, res) = post(&s, "orbit/12/actions", json!({"action": "draft"})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(sent_by_user(&github)[1].0, "OrbitPrDraft");

    // A Project on a name GitHub now resolves to Orbit's repository only looks the pull request up.
    github.rename("hardimpactdev/orbit");
    for body in &merges {
        refused("shop/12/actions", body).await;
        assert_eq!(sent_by_user(&github), [pr_id(PULL)], "{body}");
    }
    github.rename(REPOSITORY);
    write(&s, "actions", json!({"action": "merge"})).await;
    assert_eq!(sent_by_user(&github)[1].0, rest("PUT", "pulls/12/merge"));
}

#[laravel::test(app = crate::app::testing)]
async fn a_write_needs_the_nodes_grant_and_a_github_account(app: Application) {
    let s = state(&app).await;
    let github = GitHub::start().await;
    let writes = [
        ("actions", json!({"action": "merge"})),
        ("comment", json!({"body": "Hi"})),
        ("review", json!({"verdict": "approve"})),
        ("reply", json!({"threadId": THREAD, "body": "Hi"})),
        ("resolution", json!({"threadId": THREAD, "resolved": true})),
        ("reaction", json!({"content": "eyes", "reacted": true})),
        ("edit", json!({"title": "New"})),
    ];
    for (granted, status, code) in [
        (false, StatusCode::FORBIDDEN, "github.write_denied"),
        (true, StatusCode::UNAUTHORIZED, "github.auth_required"),
    ] {
        grant_write(granted).await;
        for (operation, body) in &writes {
            let (got, res) = post(&s, &format!("shop/12/{operation}"), body.clone()).await;
            assert_eq!(got, status, "{operation}: {res}");
            assert_eq!(res["error"]["code"], code, "{operation}: {res}");
        }
    }
    assert_eq!(github.sent(), []);
}

#[laravel::test(app = crate::app::testing)]
async fn githubs_refusal_of_a_write_keeps_its_reason_without_a_credential(app: Application) {
    let s = state(&app).await;
    let github = GitHub::writable().await;
    let merge = json!({"action": "merge"});
    let resolve = json!({"threadId": THREAD, "resolved": true});
    for (operation, body, refusal, status, code) in [
        ("actions", &merge, 409, 409, "github.conflict"),
        ("actions", &merge, 403, 403, "github.forbidden"),
        ("actions", &merge, 422, 422, "validation.failed"),
        ("actions", &merge, 500, 502, "github.unavailable"),
        ("resolution", &resolve, 403, 403, "github.forbidden"),
    ] {
        github.refuse_next_write(refusal, format!("Head moved for {PERSONAL_TOKEN}"));
        let (got, res) = post(&s, &format!("shop/12/{operation}"), body.clone()).await;
        assert_eq!(got.as_u16(), status, "{refusal}: {res}");
        assert_eq!(res["error"]["code"], code, "{refusal}: {res}");
        let message = res["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("Head moved for [REDACTED]"),
            "{refusal}: {message}"
        );
    }
    // A refused write changed nothing, so it queues no refresh.
    github.sent();
    drain(&app, &s).await;
    assert_eq!(github.sent(), []);
}

#[laravel::test(app = crate::app::testing)]
async fn a_review_sends_its_verdict_commit_and_inline_comments(app: Application) {
    let s = state(&app).await;
    let github = GitHub::writable().await;
    for (body, expected) in [
        (
            json!({"verdict": "approve"}),
            json!({"event": "APPROVE", "body": ""}),
        ),
        (
            json!({"verdict": "request-changes", "body": "Not yet"}),
            json!({"event": "REQUEST_CHANGES", "body": "Not yet"}),
        ),
        (
            json!({"verdict": "comment", "body": "Looks odd", "commitId": HEAD_SHA}),
            json!({"event": "COMMENT", "body": "Looks odd", "commit_id": HEAD_SHA}),
        ),
        (
            json!({"verdict": "comment", "commitId": COMMIT_SHA, "comments": [
                {"path": "src/cart.rs", "body": "One line", "line": 7, "side": "right"},
                {"path": "src/cart.rs", "body": "A range", "line": 9, "side": "RIGHT",
                 "startLine": 4, "startSide": "left"},
                {"path": "src/new.rs", "body": "The file"},
            ]}),
            json!({"event": "COMMENT", "body": "", "commit_id": COMMIT_SHA, "comments": [
                {"path": "src/cart.rs", "body": "One line", "line": 7, "side": "RIGHT"},
                {"path": "src/cart.rs", "body": "A range", "line": 9, "side": "RIGHT",
                 "start_line": 4, "start_side": "LEFT"},
                {"path": "src/new.rs", "body": "The file"},
            ]}),
        ),
    ] {
        let data = write(&s, "review", body).await;
        assert_eq!(data["id"], 80);
        assert_eq!(
            sent_by_user(&github),
            [(rest("POST", "pulls/12/reviews"), expected)]
        );
    }

    let (status, res) = post(&s, "shop/12/review", json!({"verdict": "dismiss"})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(res["error"]["code"], "validation.failed");
    assert_eq!(github.sent(), []);
}

#[laravel::test(app = crate::app::testing)]
async fn an_edit_changes_the_pull_request_or_one_comment(app: Application) {
    let s = state(&app).await;
    let github = GitHub::writable().await;
    let patch = |body: Value| (rest("PATCH", "pulls/12"), body);
    for (body, expected) in [
        (json!({"body": ""}), patch(json!({"body": ""}))),
        (
            json!({"title": " Add the cart ", "body": "Why"}),
            patch(json!({"title": "Add the cart", "body": "Why"})),
        ),
        (
            json!({"title": "Only a title"}),
            patch(json!({"title": "Only a title"})),
        ),
        (
            json!({"commentId": "IC_1", "body": " Fixed "}),
            (
                "OrbitEditComment".into(),
                json!({"id": "IC_1", "body": "Fixed"}),
            ),
        ),
    ] {
        write(&s, "edit", body).await;
        assert_eq!(sent_by_user(&github), [expected]);
    }
    assert_eq!(refreshed(&app, &s, &github).await["title"], "Only a title");

    for body in [
        json!({}),
        json!({"title": "  "}),
        json!({"commentId": "IC_1", "body": " "}),
        json!({"commentId": "IC_1", "title": "A comment has none"}),
    ] {
        let (status, res) = post(&s, "shop/12/edit", body.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {res}");
        assert_eq!(res["error"]["code"], "validation.failed", "{body}");
    }
    assert_eq!(github.sent(), []);
}

#[laravel::test(app = crate::app::testing)]
async fn a_reaction_is_added_and_removed_on_the_pull_request_or_a_comment(app: Application) {
    let s = state(&app).await;
    let github = GitHub::writable().await;
    for (content, sent) in [
        ("thumbs-up", "THUMBS_UP"),
        ("+1", "THUMBS_UP"),
        ("thumbs-down", "THUMBS_DOWN"),
        ("-1", "THUMBS_DOWN"),
        ("laugh", "LAUGH"),
        ("hooray", "HOORAY"),
        ("confused", "CONFUSED"),
        ("heart", "HEART"),
        ("rocket", "ROCKET"),
        ("EYES", "EYES"),
    ] {
        for (reacted, name, field) in [
            (true, "OrbitAddReaction", "addReaction"),
            (false, "OrbitRemoveReaction", "removeReaction"),
        ] {
            let mutation = |subject: &str| {
                (
                    name.to_owned(),
                    json!({"subjectId": subject, "content": sent}),
                )
            };
            let on_comment = json!({"subjectId": "IC_1", "content": content, "reacted": reacted});
            let data = write(&s, "reaction", on_comment).await;
            assert_eq!(data[field]["reaction"]["content"], sent, "{data}");
            assert_eq!(sent_by_user(&github), [mutation("IC_1")]);

            // Without a subject the reaction goes to the pull request itself.
            let on_pull = json!({"content": content, "reacted": reacted});
            write(&s, "reaction", on_pull).await;
            assert_eq!(sent_by_user(&github), [pr_id(PULL), mutation("PR_12")]);
        }
    }

    let unknown = json!({"content": "party", "reacted": true});
    let (status, res) = post(&s, "shop/12/reaction", unknown).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(res["error"]["code"], "validation.failed");
    assert_eq!(github.sent(), []);
}

#[laravel::test(app = crate::app::testing)]
async fn a_thread_is_answered_and_resolved_only_in_its_own_pull_request(app: Application) {
    let s = state(&app).await;
    let github = GitHub::writable().await;
    let verify = |thread: &str| ("OrbitVerifyThread".to_owned(), json!({"id": thread}));

    let data = write(
        &s,
        "reply",
        json!({"threadId": format!(" {THREAD} "), "body": " Done "}),
    )
    .await;
    assert_eq!(
        data["addPullRequestReviewThreadReply"]["comment"]["body"],
        "Done"
    );
    let reply = json!({"threadId": THREAD, "body": "Done"});
    assert_eq!(
        sent_by_user(&github),
        [verify(THREAD), ("OrbitReplyThread".into(), reply)]
    );

    for (resolved, name, field) in [
        (true, "OrbitResolveThread", "resolveReviewThread"),
        (false, "OrbitUnresolveThread", "unresolveReviewThread"),
    ] {
        let body = json!({"threadId": THREAD, "resolved": resolved});
        let data = write(&s, "resolution", body).await;
        assert_eq!(data[field]["thread"]["isResolved"], resolved, "{data}");
        assert_eq!(
            sent_by_user(&github),
            [verify(THREAD), (name.into(), json!({"threadId": THREAD}))]
        );
    }

    for (operation, body) in [
        ("reply", json!({"threadId": "PRRT_other", "body": "Done"})),
        (
            "resolution",
            json!({"threadId": "PRRT_other", "resolved": true}),
        ),
        (
            "resolution",
            json!({"threadId": "PRRT_other", "resolved": false}),
        ),
    ] {
        let (status, res) = post(&s, &format!("shop/12/{operation}"), body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{operation}: {res}");
        assert_eq!(res["error"]["code"], "github.forbidden", "{operation}");
        assert_eq!(sent_by_user(&github), [verify("PRRT_other")]);
    }

    let empty = json!({"threadId": THREAD, "body": " "});
    let (status, res) = post(&s, "shop/12/reply", empty).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(github.sent(), []);
}

#[laravel::test(app = crate::app::testing)]
async fn a_comment_is_posted_trimmed_and_never_empty(app: Application) {
    let s = state(&app).await;
    let github = GitHub::writable().await;
    let data = write(&s, "comment", json!({"body": "\n Ship it \n"})).await;
    assert_eq!(data, json!({"id": 99, "body": "Ship it"}));
    assert_eq!(
        sent_by_user(&github),
        [(
            rest("POST", "issues/12/comments"),
            json!({"body": "Ship it"})
        )]
    );

    let (status, res) = post(&s, "shop/12/comment", json!({"body": " \n"})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(res["error"]["code"], "validation.failed");
    assert_eq!(github.sent(), []);
}

/// The repositories whose pull requests GitHub listed since the last call, each with the states it was asked for.
fn listed(github: &GitHub) -> Vec<(String, Value)> {
    github
        .sent()
        .into_iter()
        .filter(|sent| sent.call == "OrbitInstallationPrListPage")
        .map(|mut sent| {
            let name = sent.body["name"].as_str().unwrap().to_owned();
            (name, sent.body["states"].take())
        })
        .collect()
}

#[laravel::test(app = crate::app::testing)]
async fn a_refresh_rereads_one_project_or_all_of_them(app: Application) {
    let s = state(&app).await;
    let github = GitHub::start().await;
    project("docs", "DO", "acme/docs", "github_app").await;
    let scan = |name: &str| {
        [
            (name.to_owned(), json!(["OPEN"])),
            (name.to_owned(), json!(["CLOSED", "MERGED"])),
        ]
    };
    // The observer takes Projects by name.
    let both = [scan("docs"), scan("shop")].concat();
    for (body, expected, stored) in [
        (json!({"project": "docs"}), scan("docs").to_vec(), 1),
        (json!({}), both.clone(), 2),
        // A blank slug names no Project.
        (json!({"project": " "}), both, 2),
    ] {
        // Both details are cached now, so only an invalidated one is read again below.
        for slug in ["shop", "docs"] {
            show(&s, slug, "view=detail").await;
        }
        github.sent();

        let (status, res) = post(&s, "refresh", body.clone()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}: {res}");
        assert_eq!(res["data"]["queued"], true, "{body}: {res}");
        assert_eq!(github.sent(), [], "{body} must not wait for GitHub");

        let rereads = usize::from(expected.len() > 2);
        for (slug, reads) in [("shop", rereads), ("docs", 1)] {
            show(&s, slug, "view=detail").await;
            let details = github.sent();
            let details = details
                .iter()
                .filter(|sent| sent.call == "OrbitInstallationPrDetail");
            assert_eq!(details.count(), reads, "{body} {slug}");
        }

        drain(&app, &s).await;
        assert_eq!(listed(&github), expected, "{body}");
        let (_, res) = call(&s, Method::GET, "/api/v1/pull-requests", None).await;
        assert_eq!(
            res["data"]["entries"].as_array().unwrap().len(),
            stored,
            "{body}: {res}"
        );
    }

    let (status, res) = post(&s, "refresh", json!({"project": "missing"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
    let (status, res) = post(&s, "refresh", json!({"project": "shop", "number": 0})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    drain(&app, &s).await;
    assert_eq!(github.sent(), [], "a refused refresh queues nothing");
}

/// `GET /pull-requests/{slug}/12?{query}`.
async fn show(s: &TestState, slug: &str, query: &str) -> (StatusCode, Value) {
    let uri = format!("/api/v1/pull-requests/{slug}/{PULL}?{query}");
    let (status, res) = call(s, Method::GET, &uri, None).await;
    assert_no_secret(&res.to_string());
    (status, res)
}

/// The paths below the repository that GitHub served since the last call, all with the App's token.
fn served(github: &GitHub) -> Vec<String> {
    let prefix = format!("GET /repos/{REPOSITORY}/");
    github
        .sent()
        .into_iter()
        .filter(|sent| !sent.call.contains("/installation"))
        .map(|sent| {
            assert_eq!(sent.bearer, INSTALLATION_TOKEN, "{}", sent.call);
            sent.call.strip_prefix(&prefix).unwrap().to_owned()
        })
        .collect()
}

#[laravel::test(app = crate::app::testing)]
async fn a_diff_is_read_whole_by_page_or_by_commit(app: Application) {
    let s = state(&app).await;
    let github = GitHub::start().await;
    let commit = format!("commits/{COMMIT_SHA}?per_page=100&page=");
    for (query, path, file, next) in [
        (
            "view=diff".to_owned(),
            "pulls/12".to_owned(),
            "src/cart.rs",
            Value::Null,
        ),
        (
            "view=diff&cursor=1".into(),
            "pulls/12/files?per_page=100&page=1".into(),
            "gen/0.rs",
            json!("2"),
        ),
        (
            "view=diff&cursor=2".into(),
            "pulls/12/files?per_page=100&page=2".into(),
            "docs/after.md",
            Value::Null,
        ),
        (
            format!("view=diff&commit={COMMIT_SHA}"),
            format!("{commit}1"),
            "src/cart.rs",
            Value::Null,
        ),
        (
            format!("view=diff&commit={COMMIT_SHA}&cursor=3"),
            format!("{commit}3"),
            "src/cart.rs",
            Value::Null,
        ),
    ] {
        // The whole diff and its first page share a cache entry, which a refresh drops.
        let refresh = json!({"project": "shop", "number": PULL});
        assert_eq!(post(&s, "refresh", refresh).await.0, StatusCode::ACCEPTED);
        let (status, res) = show(&s, "shop", &query).await;
        assert_eq!(status, StatusCode::OK, "{query}: {res}");
        assert_eq!(res["data"]["view"], "diff");
        let diff = &res["data"]["data"];
        assert!(
            diff["patch"].as_str().unwrap().contains(file),
            "{query}: {diff}"
        );
        assert_eq!(diff["nextCursor"], next, "{query}");
        assert_eq!(served(&github), [path], "{query}");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn file_contents_come_from_both_sides_of_the_change(app: Application) {
    let s = state(&app).await;
    let github = GitHub::start().await;
    let at = |path: &str, sha: &str| format!("{path}@{sha}");
    let commit = format!("old_path=src/cart.rs&new_path=src/cart.rs&commit={COMMIT_SHA}");
    for (query, old, new) in [
        (
            "old_path=src/cart.rs&new_path=src/cart.rs",
            at("src/cart.rs", BASE_SHA),
            at("src/cart.rs", HEAD_SHA),
        ),
        (
            "old_path=src/new.rs&new_path=src/new.rs&change_type=added",
            String::new(),
            at("src/new.rs", HEAD_SHA),
        ),
        (
            "old_path=src/old.rs&new_path=src/old.rs&change_type=deleted",
            at("src/old.rs", BASE_SHA),
            String::new(),
        ),
        // Only the second page of changed files names this one.
        (
            "old_path=docs/before.md&new_path=docs/after.md&change_type=renamed",
            at("docs/before.md", BASE_SHA),
            at("docs/after.md", HEAD_SHA),
        ),
        (
            &commit,
            at("src/cart.rs", PARENT_SHA),
            at("src/cart.rs", COMMIT_SHA),
        ),
    ] {
        let (status, res) = show(&s, "shop", &format!("view=file_contents&{query}")).await;
        assert_eq!(status, StatusCode::OK, "{query}: {res}");
        assert_eq!(
            res["data"]["data"],
            json!({"oldContents": old, "newContents": new}),
            "{query}"
        );
    }
    github.sent();

    // The file must be one the pull request, or the named commit, changed.
    let outside = format!("old_path=src/new.rs&new_path=src/new.rs&commit={COMMIT_SHA}");
    for query in ["old_path=.env&new_path=.env", &outside] {
        let (status, res) = show(&s, "shop", &format!("view=file_contents&{query}")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{query}: {res}");
        assert!(
            served(&github)
                .iter()
                .all(|path| !path.starts_with("contents/")),
            "{query}"
        );
    }
}

#[laravel::test(app = crate::app::testing)]
async fn a_view_refuses_malformed_options_before_it_asks_github(app: Application) {
    let s = state(&app).await;
    let github = GitHub::start().await;
    for query in [
        "view=timeline",
        "view=diff&cursor=0",
        "view=diff&cursor=next",
        "view=diff&commit=main",
        "view=file_contents",
        "view=file_contents&old_path=src/cart.rs",
        "view=file_contents&old_path=src/cart.rs&new_path=src/cart.rs&commit=main",
    ] {
        let (status, res) = show(&s, "shop", query).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{query}: {res}");
        assert_eq!(res["error"]["code"], "validation.failed", "{query}: {res}");
    }
    let (status, res) = show(&s, "missing", "view=diff").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
    assert_eq!(github.sent(), []);
}

/// Four readers at once open every view of the pull request as `token`'s user, and the detail of an unrelated one.
/// Returns what GitHub got, sorted, each with whether it came with that user's own token.
async fn open_by_four(s: &TestState, github: &GitHub, token: &str) -> Vec<(String, bool)> {
    save_personal_token(token).await;
    github.sent();
    let commit = format!("view=diff&commit={COMMIT_SHA}");
    let reader = async || {
        let (detail, activity, ..) = tokio::join!(
            show(s, "shop", "view=detail"),
            show(s, "shop", "view=activity"),
            show(s, "shop", "view=diff"),
            show(s, "shop", "view=diff&cursor=2"),
            show(s, "shop", &commit),
        );
        assert_eq!((detail.0, activity.0), (StatusCode::OK, StatusCode::OK));
        detail.1["data"]["data"]["viewer"].clone()
    };
    let (a, b, c, d) = tokio::join!(reader(), reader(), reader(), reader());
    let login = if token == PERSONAL_TOKEN {
        "octo-personal"
    } else {
        "octo-second"
    };
    assert_eq!([a, b, c, d], [login; 4]);
    let other = format!("/api/v1/pull-requests/shop/{FORK_PULL}?view=detail");
    assert_eq!(call(s, Method::GET, &other, None).await.0, StatusCode::OK);
    let mut sent: Vec<(String, bool)> = github
        .sent()
        .into_iter()
        .filter(|sent| !sent.call.contains("installation"))
        .map(|sent| (sent.call, sent.bearer == token))
        .collect();
    sent.sort();
    sent
}

#[laravel::test(app = crate::app::testing)]
async fn burst_reads_stay_bounded(app: Application) {
    let s = state(&app).await;
    let github = GitHub::writable().await;
    let observer = app.resolve::<PrObserver>().await;
    // The Project's source, which finds it by its repository ID.
    observer.refresh_all();
    drain(&app, &s).await;

    let shared = |name: &str| (name.to_owned(), false);
    let own = |name: &str| (name.to_owned(), true);
    let whole = shared(&rest("GET", "pulls/12"));
    let page = shared(&rest("GET", "pulls/12/files?per_page=100&page=2"));
    let commit = shared(&rest(
        "GET",
        &format!("commits/{COMMIT_SHA}?per_page=100&page=1"),
    ));
    let detail = shared("OrbitInstallationPrDetail");
    let activity = shared("OrbitInstallationPrActivity");
    let overlay = own("OrbitUserPrViewerOverlay");
    let reactions = own("OrbitUserPrActivityViewerOverlay");
    let sorted = |calls: &[&(String, bool)]| {
        let mut calls: Vec<_> = calls.iter().map(|call| (*call).clone()).collect();
        calls.sort();
        calls
    };

    // Each view once, and the unrelated pull request's detail with its own overlay.
    let all = [
        &whole, &page, &commit, &detail, &detail, &activity, &overlay, &overlay, &reactions,
    ];
    assert_eq!(
        open_by_four(&s, &github, PERSONAL_TOKEN).await,
        sorted(&all)
    );
    // Another user shares those views and adds only what is their own.
    let theirs = [&overlay, &overlay, &reactions];
    let second = open_by_four(&s, &github, SECOND_PERSONAL_TOKEN).await;
    assert_eq!(second, sorted(&theirs));
    assert_eq!(open_by_four(&s, &github, PERSONAL_TOKEN).await, []);

    for (change, first, then) in [
        // Checks change neither the diff nor what a user may do.
        (Change::Checks, vec![&detail], vec![]),
        (
            Change::Discussion,
            vec![&detail, &activity, &overlay, &reactions],
            vec![&overlay, &reactions],
        ),
        // The diff of a named commit outlives a push.
        (
            Change::Revision,
            vec![&whole, &page, &detail, &activity, &overlay, &reactions],
            vec![&overlay, &reactions],
        ),
    ] {
        tokio::time::pause();
        for _ in 0..5 {
            observer.hint_pr(501, REPOSITORY, PULL, change, None);
            tokio::time::advance(HINT_WINDOW / 5).await;
        }
        tokio::time::resume();
        let cache = app.resolve::<ReadCache>().await;
        github.sent();
        assert_eq!(observer.drain_once(s.github_api.as_ref(), &cache).await, 1);
        let summaries: Vec<String> = github.sent().into_iter().map(|sent| sent.call).collect();
        assert_eq!(summaries, ["OrbitInstallationPrSummary"], "{change:?}");
        let reads = open_by_four(&s, &github, PERSONAL_TOKEN).await;
        assert_eq!(reads, sorted(&first), "{change:?}");
        let reads = open_by_four(&s, &github, SECOND_PERSONAL_TOKEN).await;
        assert_eq!(reads, sorted(&then), "{change:?}");
    }
}

/// A limit on the App or on the reader's own account answers 429, never a partial view, and passes.
#[laravel::test(app = crate::app::testing)]
async fn a_rate_limit_reaches_the_reader_and_passes(app: Application) {
    let s = state(&app).await;
    let github = GitHub::writable().await;
    let api = orbit_github_api::GitHubApi::resolve_current().await;
    for (query, limited) in [
        ("view=detail", "OrbitInstallationPrDetail".to_owned()),
        ("view=detail", "OrbitUserPrViewerOverlay".into()),
        ("view=activity", "OrbitUserPrActivityViewerOverlay".into()),
        ("view=diff", rest("GET", "pulls/12")),
    ] {
        app.resolve::<PrObserver>().await.detail_cache().clear();
        github.limit_next(limited.clone());
        github.sent();
        for _ in 0..3 {
            let (status, res) = show(&s, "shop", query).await;
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{limited}: {res}");
            assert_eq!(res["error"]["code"], "github.rate_limited", "{limited}");
        }
        let asked = github.sent();
        let asked = asked.iter().filter(|sent| sent.call == limited).count();
        assert_eq!(asked, 1, "GitHub is left alone during its limit: {limited}");
        api.clear_quotas();
        let (status, res) = show(&s, "shop", query).await;
        assert_eq!(status, StatusCode::OK, "{limited}: {res}");
    }
}

/// GitHub reports a user's spent GraphQL points in a 200. The reader is woken when they reset, not before.
#[laravel::test(app = crate::app::testing)]
async fn a_spent_viewer_quota_wakes_the_reader_at_its_reset(app: Application) {
    let s = state(&app).await;
    let github = GitHub::writable().await;
    // The shared client on the observer's date, moving with tokio's clock.
    let started = tokio::time::Instant::now();
    let clock = move || OBSERVER_NOW + TimeDelta::from_std(started.elapsed()).unwrap();
    let api = orbit_github_api::GitHubApi::resolve_current().await;
    api.set_clock(std::sync::Arc::new(clock));
    let observer = app.resolve::<PrObserver>().await;
    let cache = app.resolve::<ReadCache>().await;
    let notices_after = async |seconds: u64| {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(seconds)).await;
        tokio::time::resume();
        observer.drain_once(s.github_api.as_ref(), &cache).await
    };

    for (view, overlay) in [
        ("view=detail", "OrbitUserPrViewerOverlay"),
        ("view=activity", "OrbitUserPrActivityViewerOverlay"),
    ] {
        // The observer's own clock stands still, so the second reset is as far from it as the first.
        let reset = clock() + TimeDelta::minutes(5);
        let wait = u64::try_from((reset - OBSERVER_NOW).num_seconds()).unwrap();
        github.exhaust_next(overlay, reset);
        let (status, res) = show(&s, "shop", view).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{overlay}: {res}");
        assert_eq!(res["error"]["code"], "github.rate_limited");
        github.sent();
        assert_eq!(notices_after(61).await, 0, "{overlay}");
        assert_eq!(notices_after(wait - 63).await, 0, "{overlay}");
        assert_eq!(notices_after(4).await, 1, "{overlay}");
        assert_eq!(github.sent(), [], "the wake itself reads nothing");
        let (status, res) = show(&s, "shop", view).await;
        assert_eq!(status, StatusCode::OK, "{overlay}: {res}");
    }
}

/// The merge queue facts of the pull request in one answer.
fn queue_facts(entry: &Value) -> [Option<Value>; 2] {
    ["isInMergeQueue", "mergeQueuePosition"].map(|name| entry.get(name).cloned())
}

/// The list, the lookup and the detail tell the same about the merge queue, and none of them takes a read that GitHub
/// refused for an exit.
#[laravel::test(app = crate::app::testing)]
async fn queue_fields_round_trip(app: Application) {
    let s = state(&app).await;
    let github = GitHub::start().await;
    let observer = app.resolve::<PrObserver>().await;
    let get = async |path: &str| {
        let uri = format!("/api/v1/pull-requests{path}");
        let (status, res) = call(&s, Method::GET, &uri, None).await;
        assert_no_secret(&res.to_string());
        (status, res)
    };
    let lookup = "/lookup?repository=acme/shop&number=12";
    // The facts and the sync status of the list. The lookup agrees, or it fails while the last read could not tell.
    let listed = async || {
        github.sent();
        let (_, mut list) = get("").await;
        let entry = list["data"]["entries"][0].take();
        let sync = list["data"]["sync"].take();
        for _ in 0..2 {
            let (status, mut found) = get(lookup).await;
            if sync["degraded"] == true {
                assert_eq!(status, StatusCode::BAD_GATEWAY, "{found}");
                assert_eq!(found["error"]["code"], "github.unavailable");
                let reason = found["error"]["message"].as_str().unwrap();
                assert!(sync["notice"].as_str().unwrap().contains(reason), "{sync}");
            } else {
                assert_eq!(status, StatusCode::OK, "{found}");
                assert_eq!(found["data"]["entry"].take(), entry);
            }
        }
        assert_eq!(github.sent(), [], "a stored entry asks GitHub nothing");
        (queue_facts(&entry), sync)
    };
    let queued = |position: i64| [Some(json!(true)), Some(json!(position))];

    // A repository without a merge queue, then every place in one, then out again.
    let steps = [None, Some(2), Some(1), None];
    for position in steps {
        github.queue(position);
        observer.refresh_all();
        observer.detail_cache().clear();
        drain(&app, &s).await;
        let expected = position.map_or([Some(json!(false)), None], queued);
        let (entry, sync) = listed().await;
        assert_eq!(entry, expected);
        assert_eq!(sync["degraded"], false, "{sync}");
        let (status, res) = show(&s, "shop", "view=detail").await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(queue_facts(&res["data"]["data"]), expected);
    }
    github.queue(Some(1));
    observer.refresh_all();
    drain(&app, &s).await;
    assert_eq!(listed().await.0, queued(1));

    // GitHub withholds the field: the list keeps what was last known and says so, and the detail fails.
    let secret = "ghs_SyntheticQueueToken1234567890abcd";
    let refusal = format!("Resource not accessible by integration for {secret}");
    github.withhold_queue(Some(refusal));
    let unread = async |reason: &str| {
        observer.refresh_all();
        observer.detail_cache().clear();
        drain(&app, &s).await;
        let (entry, sync) = listed().await;
        assert_eq!(entry, queued(1), "{reason}");
        assert_eq!(sync["degraded"], true, "{sync}");
        let (status, res) = show(&s, "shop", "view=detail").await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{res}");
        assert_eq!(res["error"]["code"], "github.unavailable");
        // A pull request that no row knows yet.
        let other = format!("/lookup?repository=acme/shop&number={FORK_PULL}");
        for _ in 0..2 {
            let (status, found) = get(&other).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{found}");
            assert_eq!(found["error"]["code"], "github.unavailable");
        }
        for message in [&sync["notice"], &res["error"]["message"]] {
            let message = message.as_str().unwrap();
            assert!(message.contains(reason), "{message}");
            assert!(!message.contains(secret), "{message}");
        }
    };
    unread("Resource not accessible by integration for [REDACTED]").await;

    // The installation does not grant the permission. The other facts still arrive.
    github.withhold_queue(None);
    github.queue(None);
    github.ungrant(Some("merge_queues"));
    app.resolve::<ReadCache>().await.clear();
    unread("merge_queues: read").await;

    // With the grant the same read is a confirmed exit, and the notice ends.
    github.ungrant(None);
    app.resolve::<ReadCache>().await.clear();
    observer.refresh_all();
    drain(&app, &s).await;
    let (entry, sync) = listed().await;
    assert_eq!(entry, [Some(json!(false)), None]);
    assert_eq!(sync["degraded"], false, "{sync}");
}

/// The first background read of a pull request already fails to tell its place. The row exists then, and nothing in it says
/// more than one stored before the Hub knew merge queues, but its lookup must not pass for a healthy one.
#[laravel::test(app = crate::app::testing)]
async fn a_lookup_tells_a_failed_first_read_from_an_unread_row(app: Application) {
    let s = state(&app).await;
    let github = GitHub::start().await;
    let observer = app.resolve::<PrObserver>().await;
    let lookup = async || {
        let uri = "/api/v1/pull-requests/lookup?repository=acme/shop&number=12";
        github.sent();
        let (status, res) = call(&s, Method::GET, uri, None).await;
        assert_no_secret(&res.to_string());
        assert_eq!(github.sent(), [], "the row answers");
        (status, res)
    };
    let sync = async || {
        app.resolve::<ReadCache>().await.clear();
        observer.refresh_all();
        drain(&app, &s).await;
        let (_, mut list) = call(&s, Method::GET, "/api/v1/pull-requests", None).await;
        assert_eq!(list["data"]["entries"].as_array().unwrap().len(), 1);
        list["data"]["sync"].take()
    };
    let forget = async || {
        crate::db::pull_requests::purge_project(github.project.id)
            .await
            .unwrap();
    };
    github.queue(Some(2));
    for refused in [true, false] {
        forget().await;
        let reason = if refused {
            github.ungrant(Some("merge_queues"));
            "merge_queues: read"
        } else {
            github.withhold_queue(Some("Queue backend timed out".into()));
            "Queue backend timed out"
        };
        assert_eq!(sync().await["degraded"], true, "{reason}");
        for _ in 0..2 {
            let (status, res) = lookup().await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{res}");
            assert_eq!(res["error"]["code"], "github.unavailable");
            let message = res["error"]["message"].as_str().unwrap();
            assert!(message.contains(reason), "{message}");
        }

        github.ungrant(None);
        github.withhold_queue(None);
        assert_eq!(sync().await["degraded"], false, "{reason}");
        let (status, res) = lookup().await;
        assert_eq!(status, StatusCode::OK, "{res}");
        let expected = [Some(json!(true)), Some(json!(2))];
        assert_eq!(queue_facts(&res["data"]["entry"]), expected);
    }

    // As the migration leaves a row.
    crate::db::sql(
        "UPDATE pull_requests SET in_merge_queue = NULL, merge_queue_position = NULL, merge_queue_error = NULL",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    let (status, res) = lookup().await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(queue_facts(&res["data"]["entry"]), [None, None]);
}

/// Only the reads that show the merge queue ask for it.
#[laravel::test(app = crate::app::testing)]
async fn only_queue_reads_ask_for_merge_queues(app: Application) {
    let s = state(&app).await;
    let github = GitHub::start().await;
    let asked = async |read: &str| {
        app.resolve::<ReadCache>().await.clear();
        github.sent();
        if read == "list" {
            app.resolve::<PrObserver>().await.refresh_all();
            drain(&app, &s).await;
        } else if read == "summary" {
            app.resolve::<PrObserver>()
                .await
                .refresh_pr(github.project.id, PULL);
            drain(&app, &s).await;
        } else {
            let (status, res) = show(&s, "shop", read).await;
            assert_eq!(status, StatusCode::OK, "{res}");
        }
        let sent = github.sent();
        let mut mints = sent
            .iter()
            .filter(|sent| sent.call.ends_with("/access_tokens"));
        let mint = mints.next().expect("a token request").body["permissions"].clone();
        assert!(mints.next().is_none(), "{read}");
        mint
    };
    let summary = json!({"pull_requests": "read", "merge_queues": "read", "contents": "read",
                         "checks": "read", "statuses": "read"});
    let mut detail = summary.clone();
    detail["actions"] = json!("read");
    for (read, expected) in [
        ("list", summary.clone()),
        ("summary", summary),
        ("view=detail", detail),
        (
            "view=activity",
            json!({"pull_requests": "read", "contents": "read"}),
        ),
        ("view=diff", json!({"pull_requests": "read"})),
    ] {
        assert_eq!(asked(read).await, expected, "{read}");
    }
}
