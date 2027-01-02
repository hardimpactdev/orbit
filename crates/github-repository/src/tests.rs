use axum::{
    Json, Router,
    extract::{Query, Request},
    http::HeaderMap,
    response::IntoResponse,
    routing::{any, get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle};

use super::*;
use reqwest::header::{AUTHORIZATION, HeaderValue};

const HEAD: &str = "0123456789012345678901234567890123456789";
const STALE: &str = "0000000000000000000000000000000000000000";
const TOKEN: &str = "ghs_tasks_fixture";

struct Server(String, JoinHandle<()>);

impl Server {
    async fn start(routes: Router) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock GitHub");
        let address = listener.local_addr().expect("read mock address");
        let task = tokio::spawn(async move {
            axum::serve(listener, routes)
                .await
                .expect("serve mock GitHub");
        });
        Self(format!("http://{address}"), task)
    }

    fn client(&self, prefix: &str) -> RepositoryClient {
        RepositoryClient::new(&format!("{}{prefix}", self.0), "org/app", TOKEN)
            .expect("configure mock GitHub client")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.1.abort();
    }
}

fn app_headers(headers: &HeaderMap) {
    assert_eq!(headers[AUTHORIZATION], "Bearer ghs_tasks_fixture");
    assert_eq!(headers["accept"], "application/vnd.github+json");
    assert_eq!(headers["x-github-api-version"], "2022-11-28");
    assert_eq!(headers["user-agent"], "orbit-hub");
}

fn actor() -> Value {
    json!({"id": 11, "login": "orbit[bot]", "type": "Bot"})
}

#[derive(Deserialize)]
struct Pagination {
    page: usize,
    per_page: usize,
}

#[tokio::test]
async fn reads_the_pr_and_pages_checks_and_statuses_for_its_exact_head() {
    let mock = Server::start(
        Router::new()
            .route(
                "/repos/org/app/pulls/42",
                get(|headers: HeaderMap| async move {
                    app_headers(&headers);
                    Json(json!({
                        "number": 42, "node_id": "PR_42", "user": actor(),
                        "head": {"sha": HEAD, "ref": "task/1"},
                        "base": {"sha": STALE, "ref": "main"},
                        "state": "open", "draft": false, "merged": false, "mergeable": null
                    }))
                }),
            )
            .route("/repos/org/app/commits/{sha}/check-runs", get(check_runs))
            .route("/repos/org/app/commits/{sha}/status", get(statuses)),
    )
    .await;
    let client = mock.client("");
    let pull = client.pull_request(42).await.expect("read pull request");
    assert_eq!(pull.user.login, "orbit[bot]");
    assert_eq!(pull.user.kind, "Bot");
    assert_eq!(pull.node_id, "PR_42");
    assert_eq!(pull.head.sha, HEAD);

    let runs = client
        .check_runs(&pull.head.sha)
        .await
        .expect("read checks");
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[1].name, "check-2");
    assert_eq!(runs[0].conclusion.as_deref(), Some("success"));

    let statuses = client.commit_statuses(HEAD).await.expect("read statuses");
    assert_eq!(statuses.len(), 2);
    assert_eq!(statuses[1].context, "status-2");
    assert_eq!(statuses[0].state, "pending");
}

async fn check_runs(
    headers: HeaderMap,
    axum::extract::Path(sha): axum::extract::Path<String>,
    Query(pagination): Query<Pagination>,
) -> Json<Value> {
    app_headers(&headers);
    assert_eq!(sha, HEAD);
    assert_eq!(pagination.per_page, PAGE_SIZE);
    Json(json!({"total_count": 2, "check_runs": [{
        "name": format!("check-{}", pagination.page), "head_sha": HEAD,
        "status": "completed", "conclusion": "success",
        "app": {"id": 1, "slug": "github-actions"}
    }]}))
}

async fn statuses(
    headers: HeaderMap,
    axum::extract::Path(sha): axum::extract::Path<String>,
    Query(pagination): Query<Pagination>,
) -> Json<Value> {
    app_headers(&headers);
    assert_eq!(sha, HEAD);
    assert_eq!(pagination.per_page, PAGE_SIZE);
    Json(json!({"sha": HEAD, "total_count": 2, "statuses": [{
        "context": format!("status-{}", pagination.page), "state": "pending", "target_url": null
    }]}))
}

#[tokio::test]
async fn an_unavailable_ruleset_is_told_apart_and_branch_protection_stays_strict() {
    for status in [StatusCode::FORBIDDEN, StatusCode::NOT_FOUND] {
        let mock = Server::start(
            Router::new()
                .route(
                    "/repos/org/app/rules/branches/main",
                    get(move || async move { (status, "Upgrade to GitHub Pro") }),
                )
                .route(
                    "/repos/org/app/branches/main",
                    get(move || async move { status }),
                ),
        )
        .await;
        let client = mock.client("");
        // Not an empty ruleset: the caller must decide what hidden rules mean.
        assert!(matches!(
            client.ruleset("main").await,
            Ok(BranchRules::Unread)
        ));
        assert_eq!(
            client.protection_checks("main").await.unwrap_err(),
            Error::Http(status)
        );
    }
}

#[tokio::test]
async fn a_ruleset_fails_closed_on_server_errors() {
    let mock = Server::start(Router::new().route(
        "/repos/org/app/rules/branches/main",
        get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
    ))
    .await;
    assert_eq!(
        mock.client("").ruleset("main").await.unwrap_err(),
        Error::Http(StatusCode::INTERNAL_SERVER_ERROR)
    );
}

#[tokio::test]
async fn a_ruleset_fails_closed_on_disconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let client = RepositoryClient::new(&api, "org/app", TOKEN).unwrap();
    let disconnect = async move {
        drop(listener.accept().await.unwrap());
    };
    let (result, ()) = tokio::join!(client.ruleset("main"), disconnect);
    assert_eq!(result.unwrap_err(), Error::Transport);
}

/// The rules that gate Orbit's merges are either read completely or not at all.
#[tokio::test]
async fn orbit_policy_unreadable_blocks() {
    let checks = json!({"type": "required_status_checks", "parameters": {
        "required_status_checks": [{"context": "Required checks", "integration_id": 15368}]
    }});
    let answers = [
        (StatusCode::FORBIDDEN, json!({"message": TOKEN})),
        (StatusCode::NOT_FOUND, json!({"message": TOKEN})),
        (StatusCode::BAD_GATEWAY, json!({"message": TOKEN})),
        (StatusCode::OK, json!({"message": TOKEN})),
        (
            StatusCode::OK,
            json!([{"type": "merge_queue"}, {"type": "required_status_checks"}]),
        ),
        (StatusCode::OK, json!([])),
        (StatusCode::OK, json!([checks])),
        (
            StatusCode::OK,
            json!([{"type": "deletion"}, {"type": "merge_queue", "parameters": {}}, checks]),
        ),
    ];
    let mock = Server::start(Router::new().route(
        "/repos/org/app/rules/branches/{case}",
        get(
            move |axum::extract::Path(case): axum::extract::Path<String>,
                  Query(pagination): Query<Pagination>| async move {
                if case == "paged" {
                    // The second page is missing, so the first says nothing.
                    let mut first = Json(json!([{"type": "merge_queue"}])).into_response();
                    first.headers_mut().insert(
                        LINK,
                        HeaderValue::from_static(r#"<https://other.invalid/>; rel="next""#),
                    );
                    return if pagination.page == 1 {
                        first
                    } else {
                        StatusCode::BAD_GATEWAY.into_response()
                    };
                }
                let (status, body) = answers[case.parse::<usize>().expect("a case")].clone();
                (status, Json(body)).into_response()
            },
        ),
    ))
    .await;
    let client = mock.client("");
    let read = async |case: &str| {
        client.ruleset(case).await.map(|rules| match rules {
            BranchRules::Known(rules) => Some((rules.merge_queue, rules.checks.len())),
            BranchRules::Unread => None,
            BranchRules::UnavailableByPlan => panic!("{case}: no plan refused it"),
        })
    };
    for case in ["0", "1"] {
        assert_eq!(read(case).await, Ok(None), "{case}");
    }
    let unavailable = Err(Error::Http(StatusCode::BAD_GATEWAY));
    assert_eq!(read("2").await, unavailable);
    assert_eq!(read("paged").await, unavailable);
    for case in ["3", "4"] {
        assert_eq!(read(case).await, Err(Error::Response), "{case}");
    }
    assert_eq!(read("5").await, Ok(Some((false, 0))));
    assert_eq!(read("6").await, Ok(Some((false, 1))));
    assert_eq!(read("7").await, Ok(Some((true, 1))));
    let error = client.ruleset("2").await.unwrap_err();
    assert!(!format!("{error} {error:?}").contains(TOKEN));
}

/// Only GitHub's own words about the plan say that a private repository has no rulesets. Any other refusal says nothing.
#[tokio::test]
async fn a_ruleset_the_plan_does_not_offer_is_told_apart_from_an_unread_one() {
    const PLAN: &str =
        "Upgrade to GitHub Pro or make this repository public to enable this feature.";
    let message =
        |text: &str| json!({"message": text, "documentation_url": "https://docs.github.com/rest"});
    let rule = |kind: &str| json!([{"type": kind, "parameters": {}}]);
    let cases = [
        (StatusCode::FORBIDDEN, message(PLAN), "plan"),
        (
            StatusCode::FORBIDDEN,
            message("Upgrade to GitHub Team to enable this feature."),
            "plan",
        ),
        (StatusCode::NOT_FOUND, message(PLAN), "unread"),
        (
            StatusCode::FORBIDDEN,
            message("Resource not accessible by integration"),
            "unread",
        ),
        (StatusCode::FORBIDDEN, json!(PLAN), "unread"),
        (StatusCode::NOT_FOUND, message("Not Found"), "unread"),
        (StatusCode::OK, json!([]), "nothing"),
        (StatusCode::OK, rule("deletion"), "nothing"),
        (StatusCode::OK, rule("pull_request"), "nothing"),
        (StatusCode::OK, rule("merge_queue"), "nothing"),
        (StatusCode::OK, rule("workflows"), "results"),
        (StatusCode::OK, rule("code_scanning"), "results"),
        (StatusCode::OK, rule("a_rule_of_tomorrow"), "results"),
    ];
    let answers = cases.clone();
    let mock = Server::start(Router::new().route(
        "/repos/org/app/rules/branches/{case}",
        get(
            move |axum::extract::Path(case): axum::extract::Path<usize>| async move {
                let (status, body, _) = answers[case].clone();
                (status, Json(body))
            },
        ),
    ))
    .await;
    let client = mock.client("");
    for (index, (status, body, expected)) in cases.iter().enumerate() {
        let read = match client.ruleset(&index.to_string()).await.unwrap() {
            BranchRules::UnavailableByPlan => "plan",
            BranchRules::Unread => "unread",
            BranchRules::Known(rules) if rules.other_results => "results",
            BranchRules::Known(rules) => {
                assert!(rules.checks.is_empty());
                "nothing"
            }
        };
        assert_eq!(read, *expected, "{status} {body}");
    }
}

const GITHUB_TREE: &str = "1111111111111111111111111111111111111111";
const WORKFLOWS_TREE: &str = "2222222222222222222222222222222222222222";

type Trees = std::collections::HashMap<&'static str, (StatusCode, Value)>;

fn tree(entries: &[(&str, &str, Option<&str>)]) -> (StatusCode, Value) {
    let entries: Vec<_> = entries
        .iter()
        .map(|(path, kind, sha)| json!({"path": path, "mode": "100644", "type": kind, "sha": sha}))
        .collect();
    (
        StatusCode::OK,
        json!({"sha": GITHUB_TREE, "tree": entries, "truncated": false}),
    )
}

/// The complete trees of [`HEAD`] whose `.github/workflows` holds `files`.
fn trees(files: &[&str]) -> Trees {
    let files: Vec<_> = files
        .iter()
        .map(|file| (*file, "blob", Some(STALE)))
        .collect();
    Trees::from([
        (
            HEAD,
            tree(&[
                ("README.md", "blob", Some(STALE)),
                (".github", "tree", Some(GITHUB_TREE)),
            ]),
        ),
        (
            GITHUB_TREE,
            tree(&[("workflows", "tree", Some(WORKFLOWS_TREE))]),
        ),
        (WORKFLOWS_TREE, tree(&files)),
    ])
}

/// [`RepositoryClient::has_workflows`] of [`HEAD`], and the trees it asked for in order. A tree the fixture lacks fails
/// the test.
async fn has_workflows(trees: Trees) -> (Result<bool>, Vec<String>) {
    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = std::sync::Arc::clone(&asked);
    let mock = Server::start(Router::new().route(
        "/repos/org/app/git/trees/{sha}",
        get(
            move |headers: HeaderMap,
                  axum::extract::RawQuery(query): axum::extract::RawQuery,
                  axum::extract::Path(sha): axum::extract::Path<String>| async move {
                app_headers(&headers);
                assert_eq!(query, None, "one directory at a time");
                seen.lock().unwrap().push(sha.clone());
                let (status, body) = trees[sha.as_str()].clone();
                (status, Json(body))
            },
        ),
    ))
    .await;
    let found = mock.client("").has_workflows(HEAD).await;
    let asked = asked.lock().unwrap().clone();
    (found, asked)
}

#[tokio::test]
async fn workflows_are_absent_only_where_the_trees_of_the_exact_commit_show_none() {
    let bare = Trees::from([(HEAD, tree(&[("README.md", "blob", Some(STALE))]))]);
    assert_eq!(has_workflows(bare).await, (Ok(false), vec![HEAD.into()]));
    let mut other = trees(&[]);
    other.insert(
        GITHUB_TREE,
        tree(&[("dependabot.yml", "blob", Some(STALE))]),
    );
    assert_eq!(
        has_workflows(other).await,
        (Ok(false), vec![HEAD.into(), GITHUB_TREE.into()])
    );
    let all = vec![
        HEAD.to_owned(),
        GITHUB_TREE.to_owned(),
        WORKFLOWS_TREE.to_owned(),
    ];
    for (files, found) in [
        (&[][..], false),
        (&["README.md", "ci.yml.disabled", "yml"], false),
        (&["ci.yml"], true),
        (&["README.md", "release.yaml"], true),
        (&["CI.YML"], true),
        (&["Release.Yaml"], true),
    ] {
        assert_eq!(
            has_workflows(trees(files)).await,
            (Ok(found), all.clone()),
            "{files:?}"
        );
    }
}

#[tokio::test]
async fn an_unread_truncated_or_ambiguous_tree_never_proves_that_workflows_are_absent() {
    let levels = [HEAD, GITHUB_TREE, WORKFLOWS_TREE];
    for level in levels {
        for status in [
            StatusCode::FORBIDDEN,
            StatusCode::NOT_FOUND,
            StatusCode::CONFLICT,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::ACCEPTED,
        ] {
            let mut answers = trees(&[]);
            answers.get_mut(level).unwrap().0 = status;
            assert_eq!(
                has_workflows(answers).await.0,
                Err(Error::Http(status)),
                "{level} {status}"
            );
        }
        for (field, value) in [
            ("truncated", json!(true)),
            ("truncated", Value::Null),
            ("tree", Value::Null),
        ] {
            let mut answers = trees(&[]);
            answers.get_mut(level).unwrap().1[field] = value;
            assert_eq!(
                has_workflows(answers).await.0,
                Err(Error::Response),
                "{level} {field}"
            );
        }
    }
    // A symlink is a blob, a submodule a commit. Neither says what is behind it.
    for (level, name) in [(HEAD, ".github"), (GITHUB_TREE, "workflows")] {
        for (kind, sha) in [
            ("blob", Some(WORKFLOWS_TREE)),
            ("commit", Some(WORKFLOWS_TREE)),
            ("tree", None),
            ("tree", Some("main")),
        ] {
            let mut answers = trees(&[]);
            answers.insert(level, tree(&[(name, kind, sha)]));
            assert_eq!(
                has_workflows(answers).await.0,
                Err(Error::Response),
                "{name} {kind} {sha:?}"
            );
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let client = RepositoryClient::new(&api, "org/app", TOKEN).unwrap();
    assert_eq!(
        client.has_workflows("main").await,
        Err(Error::Invalid("commit SHA"))
    );
    let disconnect = async move {
        drop(listener.accept().await.unwrap());
    };
    let (result, ()) = tokio::join!(client.has_workflows(HEAD), disconnect);
    assert_eq!(result, Err(Error::Transport));
}

#[tokio::test]
async fn a_queue_target_needs_every_field_and_keeps_an_absent_queue_apart() {
    let complete = json!({
        "repository": {
            "nameWithOwner": "org/app", "defaultBranchRef": {"name": "main", "target": {"oid": HEAD}},
            "mergeQueue": {"id": "MQ_1"}
        },
        "node": {
            "state": "OPEN", "isDraft": false, "headRefOid": HEAD, "baseRefName": "main",
            "baseRepository": {"nameWithOwner": "org/app"},
            "mergeQueue": {"id": "MQ_1"}, "mergeQueueEntry": null,
            "timelineItems": {"nodes": [
                {"__typename": "AddedToMergeQueueEvent", "id": "A1"},
                {"__typename": "RemovedFromMergeQueueEvent", "id": "R1", "reason": "MERGE_CONFLICT",
                    "beforeCommit": {"oid": HEAD}},
                {"__typename": "RemovedFromMergeQueueEvent", "id": "R2", "reason": null, "beforeCommit": null},
                {"__typename": "ReopenedEvent", "id": "O1"}
            ]}
        }
    });
    let reply = std::sync::Arc::new(std::sync::Mutex::new(json!({"data": complete})));
    let answered = std::sync::Arc::clone(&reply);
    let mock = Server::start(Router::new().route(
        "/graphql",
        post(
            move |headers: HeaderMap, Json(body): Json<Value>| async move {
                app_headers(&headers);
                assert_eq!(
                    body["variables"],
                    json!({"id": "PR_42", "owner": "org", "name": "app", "branch": "main"})
                );
                let window = format!("timelineItems(last: {QUEUE_EVENTS},");
                assert!(body["query"].as_str().unwrap().contains(&window));
                Json(answered.lock().unwrap().clone())
            },
        ),
    ))
    .await;
    let client = mock.client("");
    let event = |id: &str, change| QueueEvent {
        id: id.into(),
        change,
    };
    let removed = |reason: Option<&str>, head: Option<&str>| QueueChange::Removed {
        reason: reason.map(Into::into),
        head: head.map(Into::into),
    };
    let expected = QueueTarget {
        repository: "org/app".into(),
        default_branch: Some("main".into()),
        default_tip: Some(HEAD.into()),
        branch_queue: Some("MQ_1".into()),
        base_repository: Some("org/app".into()),
        base_branch: "main".into(),
        head: HEAD.into(),
        open: true,
        draft: false,
        pull_queue: Some("MQ_1".into()),
        queued: false,
        events: vec![
            event("A1", QueueChange::Added),
            event("R1", removed(Some("MERGE_CONFLICT"), Some(HEAD))),
            event("R2", removed(None, None)),
            event("O1", QueueChange::Reopened),
        ],
    };
    assert_eq!(
        client.queue_target("PR_42", "main").await,
        Ok(expected.clone())
    );

    for pointer in ["/data/repository", "/data/node"] {
        let fields = json!({"data": complete}).pointer(pointer).unwrap().clone();
        for field in fields.as_object().unwrap().keys() {
            let mut partial = json!({"data": complete});
            partial
                .pointer_mut(pointer)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove(field);
            *reply.lock().unwrap() = partial;
            assert_eq!(
                client.queue_target("PR_42", "main").await,
                Err(Error::Response.into()),
                "{pointer}/{field}"
            );
        }
        let mut absent = json!({"data": complete});
        *absent.pointer_mut(pointer).unwrap() = Value::Null;
        *reply.lock().unwrap() = absent;
        assert_eq!(
            client.queue_target("PR_42", "main").await,
            Err(Error::Response.into()),
            "{pointer}"
        );
    }

    let mut without = complete.clone();
    without["repository"]["mergeQueue"] = Value::Null;
    without["node"]["mergeQueue"] = Value::Null;
    *reply.lock().unwrap() = json!({"data": without});
    assert_eq!(
        client.queue_target("PR_42", "main").await,
        Ok(QueueTarget {
            branch_queue: None,
            pull_queue: None,
            ..expected
        })
    );
    // An error beside usable data is still an error, and its words lose the credential.
    *reply.lock().unwrap() = json!({
        "data": complete, "errors": [{"type": "FORBIDDEN", "message": format!("No access for {TOKEN}")}]
    });
    let failure = client.queue_target("PR_42", "main").await.unwrap_err();
    assert_eq!(failure.error, Error::GraphQl);
    assert_eq!(failure.message.as_deref(), Some("No access for [REDACTED]"));
}

#[tokio::test]
async fn squash_merge_sends_only_the_reviewed_head_and_method_and_preserves_http_errors() {
    use axum::{extract::Path, routing::put};

    let server = Server::start(Router::new().route(
        "/repos/org/app/pulls/{number}/merge",
        put(
            |Path(number): Path<u16>, Json(body): Json<Value>| async move {
                assert_eq!(body, json!({"sha": HEAD, "merge_method": "squash"}));
                StatusCode::from_u16(number).unwrap()
            },
        ),
    ))
    .await;
    let client = server
        .client("")
        .with_refresh(Refresh::new(|| panic!("a merge must not be replayed")));
    client.squash_merge(200, HEAD).await.unwrap();
    for status in [
        StatusCode::UNAUTHORIZED,
        StatusCode::METHOD_NOT_ALLOWED,
        StatusCode::CONFLICT,
        StatusCode::BAD_GATEWAY,
    ] {
        assert_eq!(
            client.squash_merge(status.as_u16().into(), HEAD).await,
            Err(Error::Http(status))
        );
    }
}

#[tokio::test]
async fn enqueue_binds_the_expected_head_and_refuses_graphql_errors() {
    let mock = Server::start(Router::new().route(
        "/api/graphql",
        post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            app_headers(&headers);
            assert!(
                body["query"]
                    .as_str()
                    .expect("mutation")
                    .contains("enqueuePullRequest")
            );
            let input = &body["variables"]["input"];
            assert_eq!(input["pullRequestId"], "PR_42");
            let data = json!({"enqueuePullRequest": {"mergeQueueEntry": {"id": "MQE_42"}}});
            match input["expectedHeadOid"].as_str() {
                Some(HEAD) => Json(json!({"data": data})),
                Some(STALE) => Json(json!({"data": data, "errors": [{"message": "head changed"}]})),
                oid => panic!("unexpected expectedHeadOid: {oid:?}"),
            }
        }),
    ))
    .await;
    let client = mock.client("/api/v3/");
    assert!(!format!("{client:?}").contains(TOKEN));
    let entry = client
        .enqueue("PR_42", HEAD)
        .await
        .expect("enqueue at the approved head");
    assert_eq!(entry.id, "MQE_42");
    assert_eq!(client.enqueue("PR_42", STALE).await, Err(Error::GraphQl));
    assert_eq!(
        client.enqueue_detailed("PR_42", STALE).await,
        Err(QueueError {
            error: Error::GraphQl,
            kind: None,
            message: Some("head changed".into()),
        })
    );
    assert_eq!(
        client.enqueue("PR_42", "main").await,
        Err(Error::Invalid("head SHA"))
    );
}

#[tokio::test]
async fn queue_state_reads_the_entry_at_the_head_and_the_base_branch_queue() {
    let mock = Server::start(Router::new().route(
        "/api/graphql",
        post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            app_headers(&headers);
            let query = body["query"].as_str().expect("query");
            assert!(query.contains("mergeQueue { id }"));
            assert!(query.contains("mergeQueueEntry { id }"));
            let entry = |id: &str| json!({"id": id});
            let (queue, queued) = match body["variables"]["id"].as_str() {
                Some("PR_QUEUED") => (Some(entry("MQ_1")), Some(entry("MQE_1"))),
                Some("PR_ENTRY_WITHOUT_QUEUE") => (None, Some(entry("MQE_1"))),
                Some("PR_AVAILABLE") => (Some(entry("MQ_1")), None),
                Some("PR_UNAVAILABLE") => (None, None),
                Some("PR_MISSING") => {
                    return Json(
                        json!({"data":{"node":{"headRefOid": HEAD, "mergeQueueEntry": null}}}),
                    );
                }
                Some("PR_EMPTY") => (Some(entry("")), Some(entry(""))),
                Some("PR_EMPTY_ENTRY") => (Some(entry("MQ_1")), Some(entry(""))),
                id => panic!("unexpected pull request: {id:?}"),
            };
            Json(json!({"data": {"node": {
                "headRefOid": HEAD, "mergeQueue": queue, "mergeQueueEntry": queued
            }}}))
        }),
    ))
    .await;
    let client = mock.client("/api/v3/");
    let state = async |id: &str, head: &str| client.queue_state(id, head).await;
    assert_eq!(state("PR_QUEUED", HEAD).await, Ok(QueueState::Queued));
    assert_eq!(state("PR_AVAILABLE", HEAD).await, Ok(QueueState::Available));
    assert_eq!(
        state("PR_UNAVAILABLE", HEAD).await,
        Ok(QueueState::Unavailable)
    );
    for (id, head) in [
        ("PR_QUEUED", STALE),
        ("PR_ENTRY_WITHOUT_QUEUE", STALE),
        ("PR_UNAVAILABLE", STALE),
        ("PR_MISSING", HEAD),
        ("PR_EMPTY", HEAD),
        ("PR_EMPTY_ENTRY", HEAD),
    ] {
        assert_eq!(state(id, head).await, Err(Error::Response), "{id}");
    }
}

#[tokio::test]
async fn reads_and_posts_pr_comments_using_the_issue_comments_endpoint() {
    let mock = Server::start(
        Router::new().route(
            "/repos/org/app/issues/42/comments",
            get(
                |headers: HeaderMap, Query(pagination): Query<Pagination>| async move {
                    app_headers(&headers);
                    let mut response = Json(json!([comment(pagination.page)])).into_response();
                    if pagination.page == 1 {
                        response.headers_mut().insert(
                            LINK,
                            HeaderValue::from_static(
                                r#"<https://other.invalid/comments?page=2>; rel="next""#,
                            ),
                        );
                    }
                    response
                },
            )
            .post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                app_headers(&headers);
                assert_eq!(body, json!({"body": "Ready for review"}));
                (StatusCode::CREATED, Json(comment(3)))
            }),
        ),
    )
    .await;
    let client = mock.client("");
    let comments = client.comments(42).await.expect("list comments");
    assert_eq!(
        comments
            .iter()
            .map(|comment| comment.id)
            .collect::<Vec<_>>(),
        [1, 2]
    );
    assert_eq!(
        client
            .create_comment(42, "Ready for review")
            .await
            .expect("post comment")
            .id,
        3
    );
}

fn comment(id: usize) -> Value {
    json!({"id": id, "body": "Ready for review", "user": actor(), "html_url": "https://github.com/org/app/pull/42"})
}

#[tokio::test]
async fn a_wrong_head_or_incomplete_ci_read_fails_closed() {
    let mock = Server::start(Router::new().fallback(any(|request: Request| async move {
        match request.uri().path().rsplit('/').next() {
            Some("check-runs") => Json(json!({"total_count": 1, "check_runs": [{
                "name": "check", "head_sha": STALE, "status": "completed", "conclusion": "success"
            }]}))
            .into_response(),
            Some("status") => {
                Json(json!({"sha": HEAD, "total_count": 1, "statuses": []})).into_response()
            }
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    })))
    .await;
    let client = mock.client("");
    assert_eq!(client.check_runs(HEAD).await, Err(Error::Response));
    assert_eq!(client.commit_statuses(HEAD).await, Err(Error::Response));
    assert_eq!(
        client.pull_request(42).await,
        Err(Error::Http(StatusCode::NOT_FOUND))
    );
}

#[test]
fn workflow_runs_are_read_from_actions_details_urls() {
    assert_eq!(
        workflow_run("https://github.com/o/r/actions/runs/123/job/456"),
        Some(123)
    );
    assert_eq!(
        workflow_run("https://github.com/o/r/actions/runs/123?pr=1"),
        Some(123)
    );
    assert_eq!(workflow_run("https://ci.example/build/123"), None);
    assert_eq!(
        workflow_run("https://github.com/o/r/actions/runs/x/job/1"),
        None
    );
}

#[tokio::test]
async fn closes_a_pull_request_and_reports_githubs_refusal() {
    let mock = Server::start(
        Router::new()
            .route(
                "/repos/org/app/pulls/42",
                axum::routing::patch(|headers: HeaderMap, Json(body): Json<Value>| async move {
                    app_headers(&headers);
                    assert_eq!(body, json!({"state": "closed"}));
                    Json(json!({"number": 42, "state": "closed"}))
                }),
            )
            .route(
                "/repos/org/app/pulls/43",
                axum::routing::patch(|| async { StatusCode::UNPROCESSABLE_ENTITY }),
            ),
    )
    .await;
    let client = mock.client("");
    client
        .close_pull_request(42)
        .await
        .expect("close the pull request");
    assert_eq!(
        client.close_pull_request(43).await,
        Err(Error::Http(StatusCode::UNPROCESSABLE_ENTITY))
    );
    assert_eq!(
        client.close_pull_request(44).await,
        Err(Error::Http(StatusCode::NOT_FOUND))
    );
}

#[tokio::test]
async fn draft_origin_distinguishes_bot_drafts_from_external_redrafts() {
    let reply = std::sync::Arc::new(std::sync::Mutex::new(json!({})));
    let answered = std::sync::Arc::clone(&reply);
    let mock = Server::start(Router::new().route(
        "/graphql",
        post(
            move |headers: HeaderMap, Json(body): Json<Value>| async move {
                app_headers(&headers);
                assert_eq!(body["variables"], json!({"id": "PR_42"}));
                let query = body["query"].as_str().unwrap();
                assert!(query.contains("CONVERT_TO_DRAFT_EVENT"));
                assert!(query.contains("READY_FOR_REVIEW_EVENT"));
                Json(answered.lock().unwrap().clone())
            },
        ),
    ))
    .await;
    let client = mock.client("");
    let pull = PullRequest {
        number: 42,
        node_id: "PR_42".into(),
        user: Actor {
            id: 18,
            login: "orbit[bot]".into(),
            kind: "Bot".into(),
        },
        head: Branch {
            sha: HEAD.into(),
            name: "task-42".into(),
            repo: None,
        },
        base: Branch {
            sha: HEAD.into(),
            name: "main".into(),
            repo: None,
        },
        state: "open".into(),
        draft: true,
        merged: false,
        merged_at: None,
        merge_commit_sha: None,
        mergeable: Some(true),
        changed_files: None,
    };

    let cases = [
        (
            json!({"data": {"node": {"isDraft": false, "timelineItems": {"nodes": []}}}}),
            Ok(DraftOrigin::Ready),
        ),
        (
            json!({"data": {"node": {"isDraft": true, "timelineItems": {"nodes": []}}}}),
            Ok(DraftOrigin::OpenedAsDraft),
        ),
        (
            json!({"data": {"node": {"isDraft": true, "timelineItems": {"nodes": [
                {"__typename": "ConvertToDraftEvent", "actor": {"__typename": "Bot", "databaseId": 331_678_173}}
            ]}}}}),
            Ok(DraftOrigin::ConvertedByBot(331_678_173)),
        ),
        (
            json!({"data": {"node": {"isDraft": true, "timelineItems": {"nodes": [
                {"__typename": "ConvertToDraftEvent", "actor": {"__typename": "User"}}
            ]}}}}),
            Ok(DraftOrigin::External),
        ),
        (
            json!({"data": {"node": {"isDraft": true, "timelineItems": {"nodes": [
                {"__typename": "ConvertToDraftEvent", "actor": null}
            ]}}}}),
            Ok(DraftOrigin::External),
        ),
        (
            json!({"data": {"node": {"isDraft": true, "timelineItems": {"nodes": [
                {"__typename": "ReadyForReviewEvent"}
            ]}}}}),
            Ok(DraftOrigin::External),
        ),
        (
            json!({"errors": [{"message": "rate limited"}]}),
            Err(Error::GraphQl),
        ),
        (json!({"data": {"node": null}}), Err(Error::Response)),
    ];
    for (payload, expected) in cases {
        *reply.lock().unwrap() = payload;
        assert_eq!(client.draft_origin(&pull).await, expected);
    }
}
