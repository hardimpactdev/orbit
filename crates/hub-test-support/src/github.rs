//! GitHub App fixtures shared by Hub resource tests.
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use chrono::{DateTime, TimeDelta, Utc};
use laravel::http::client::{self, FakeResponse, HttpFake, Request};
use orbit_hub_core::{
    db::{self, github_auth, projects},
    testing::SERVING_NODE,
};
use serde_json::{Value, json};

pub const TEST_KEY: &str = include_str!("../fixtures/test_app_key.pem");
pub const TEST_KEY_PKCS8: &str = include_str!("../fixtures/test_app_key_pkcs8.pem");

pub async fn store_app(key: &str) {
    store_app_with_secret(key, None).await;
}

pub async fn store_app_with_secret(key: &str, secret: Option<&str>) {
    let identity = db::github::Identity {
        app_id: 77,
        slug: "orbit-acme".into(),
        name: "Orbit Acme".into(),
        owner: "acme".into(),
        owner_type: db::github::OwnerType::Organization,
        url: "https://github.com/apps/orbit-acme".into(),
    };
    assert!(
        db::github::insert_app(&identity, key, secret, None, Utc::now())
            .await
            .expect("valid Hub test fixture")
    );
}

/// The repository of [`GitHub`]'s Project `shop`.
pub const REPOSITORY: &str = "acme/shop";
/// The open pull request of every repository on [`GitHub`], from a branch of the same repository.
pub const PULL: i64 = 12;
/// A pull request whose head branch lives in a fork.
pub const FORK_PULL: i64 = 13;
/// A review thread of [`PULL`] in [`REPOSITORY`]. GitHub places every other thread in another pull request.
pub const THREAD: &str = "PRRT_shop";
pub const HEAD_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
pub const BASE_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
/// A commit of [`PULL`] that changes only `src/cart.rs`, and its parent.
pub const COMMIT_SHA: &str = "cccccccccccccccccccccccccccccccccccccccc";
pub const PARENT_SHA: &str = "dddddddddddddddddddddddddddddddddddddddd";

/// Synthetic credentials. [`GitHub`] accepts these user tokens and no other.
pub const OAUTH_TOKEN: &str = "ghu_SyntheticOAuthToken000000000000001";
pub const REFRESHED_TOKEN: &str = "ghu_SyntheticRefreshedToken00000000002";
pub const PERSONAL_TOKEN: &str = "ghp_SyntheticPersonalToken000000000003";
pub const SECOND_PERSONAL_TOKEN: &str = "ghp_SyntheticSecondPersonalToken000004";
/// A well-formed token that [`GitHub`] rejects.
pub const REJECTED_TOKEN: &str = "ghp_SyntheticRejectedToken000000000005";
pub const REFRESH_TOKEN: &str = "ghr_SyntheticRefreshToken0000000000006";
pub const INSTALLATION_TOKEN: &str = "ghs_SyntheticInstallationToken00000007";
pub const CLIENT_ID: &str = "Iv1.synthetic";
/// The App's client secret. [`GitHub`] refuses a token refresh with any other.
pub const CLIENT_SECRET: &str = "synthetic-client-secret-current";
pub const STALE_CLIENT_SECRET: &str = "synthetic-client-secret-stale";

const SECRETS: [&str; 9] = [
    OAUTH_TOKEN,
    REFRESHED_TOKEN,
    PERSONAL_TOKEN,
    SECOND_PERSONAL_TOKEN,
    REJECTED_TOKEN,
    REFRESH_TOKEN,
    INSTALLATION_TOKEN,
    CLIENT_SECRET,
    STALE_CLIENT_SECRET,
];

/// Asserts that `text`, such as an answer or a stored column, holds none of the synthetic credentials.
#[track_caller]
pub fn assert_no_secret(text: &str) {
    for secret in SECRETS {
        assert!(!text.contains(secret), "a GitHub credential leaked: {text}");
    }
}

/// Records a Project on `repository` (`owner/name`).
pub async fn project(
    slug: &str,
    code: &str,
    repository: &str,
    source_access: &str,
) -> projects::Project {
    projects::insert_project(
        &projects::ProjectFields {
            name: slug.into(),
            slug: slug.into(),
            code: code.into(),
            kind: "app".into(),
            repository_url: Some(format!("https://github.com/{repository}")),
            repository_identity: Some(format!("github.com/{repository}")),
            source_access: source_access.into(),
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
    .expect("valid Hub test fixture")
}

/// Saves `token` as the personal GitHub auth of the test caller's profile.
pub async fn save_personal_token(token: &str) {
    let (login, id) = viewer(token).expect("a user token the fake GitHub accepts");
    github_auth::upsert_personal_token(0, login, id, None, token, Utc::now())
        .await
        .expect("valid Hub test fixture");
}

/// Connects the test caller's profile over OAuth with [`OAUTH_TOKEN`], which expires after `lifetime`.
pub async fn connect_oauth(lifetime: TimeDelta) {
    let now = Utc::now();
    let (login, id) = viewer(OAUTH_TOKEN).expect("a user token the fake GitHub accepts");
    github_auth::upsert_user_token(&github_auth::NewUserToken {
        profile_id: 0,
        github_login: login,
        github_user_id: id,
        avatar_url: None,
        access_token: OAUTH_TOKEN,
        access_token_expires_at: Some(now + lifetime),
        refresh_token: Some(REFRESH_TOKEN),
        refresh_token_expires_at: Some(now + TimeDelta::days(180)),
        expected_generation: None,
        now,
    })
    .await
    .expect("valid Hub test fixture");
}

/// Lets the test caller's node write to GitHub, or not.
pub async fn grant_write(granted: bool) {
    github_auth::set_node_write_github(SERVING_NODE, granted, Utc::now())
        .await
        .expect("valid Hub test fixture");
}

/// One request [`GitHub`] got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    /// The operation's name for GraphQL, otherwise the method and path, such as `PUT /repos/acme/shop/pulls/12/merge`.
    pub call: String,
    /// The bearer token, empty without one.
    pub bearer: String,
    /// The variables for GraphQL, otherwise the JSON body.
    pub body: Value,
}

impl Sent {
    fn new(request: &Request) -> Self {
        let body: Value = request.json().unwrap_or(Value::Null);
        let url = request.url();
        let path = url.strip_prefix("https://api.github.com").unwrap_or(url);
        let (call, body) = if path == "/graphql" {
            (operation(&body).to_owned(), body["variables"].clone())
        } else {
            (format!("{} {path}", request.method()), body)
        };
        let bearer = request
            .header("authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
            .unwrap_or_default()
            .to_owned();
        Self { call, bearer, body }
    }
}

/// The name of a GraphQL operation, read from the query as GitHub does.
fn operation(body: &Value) -> &str {
    body["query"]
        .as_str()
        .and_then(|query| query.split_whitespace().nth(1))
        .and_then(|name| name.split('(').next())
        .expect("a named GraphQL operation")
}

/// What [`PULL`] looks like on GitHub now. Writes change it, so a later read shows what they did.
struct Remote {
    state: &'static str,
    draft: bool,
    title: String,
    /// The next write answers with this status and message.
    refusal: Option<(u16, String)>,
    /// The next such call answers with this rate limit.
    limited: Option<(String, FakeResponse)>,
    /// The name GitHub gives the repository of a pull request it is asked about.
    canonical: &'static str,
    /// Its position in the merge queue.
    queued: Option<i64>,
    /// What GitHub says instead of the merge queue facts.
    withheld: Option<String>,
    /// A permission that the installation did not accept.
    ungranted: Option<&'static str>,
}

/// A fake GitHub behind the Hub's HTTP client, with the App installed on every repository, and a Project `shop` on
/// [`REPOSITORY`]. It panics on a request it does not know, so nothing reaches the network.
pub struct GitHub {
    pub project: projects::Project,
    remote: Arc<Mutex<Remote>>,
    http: HttpFake,
    taken: AtomicUsize,
}

impl GitHub {
    /// GitHub, the App and the Project. The caller has no GitHub token and its node no write grant.
    pub async fn start() -> Self {
        store_app(TEST_KEY).await;
        let project = project("shop", "SH", REPOSITORY, "github_app").await;
        let remote = Arc::new(Mutex::new(Remote {
            state: "OPEN",
            draft: false,
            title: "Add a cart".into(),
            refusal: None,
            limited: None,
            canonical: REPOSITORY,
            queued: None,
            withheld: None,
            ungranted: None,
        }));
        let answering = Arc::clone(&remote);
        let http = client::fake()
            .with("*", move |request: &Request| {
                answering
                    .lock()
                    .expect("no test panics while it holds the fake GitHub")
                    .answer(request)
            })
            .prevent_stray_requests();
        Self {
            project,
            remote,
            http,
            taken: AtomicUsize::new(0),
        }
    }

    /// [`Self::start`] with the node's write grant and [`PERSONAL_TOKEN`] saved.
    pub async fn writable() -> Self {
        let github = Self::start().await;
        grant_write(true).await;
        save_personal_token(PERSONAL_TOKEN).await;
        github
    }

    /// The requests since the last call, in order.
    pub fn sent(&self) -> Vec<Sent> {
        let sent = self.http.sent();
        let taken = self.taken.swap(sent.len(), Ordering::Relaxed);
        sent[taken..].iter().map(Sent::new).collect()
    }

    /// Renames the repository on GitHub, which still answers its old name.
    pub fn rename(&self, canonical: &'static str) {
        self.remote
            .lock()
            .expect("no test panics while it holds the fake GitHub")
            .canonical = canonical;
    }

    /// Puts the pull request at a position in the merge queue, or takes it out.
    pub fn queue(&self, position: Option<i64>) {
        self.remote
            .lock()
            .expect("no test panics while it holds the fake GitHub")
            .queued = position;
    }

    /// Makes GitHub answer the merge queue entry of every pull request with this error, or no longer.
    pub fn withhold_queue(&self, message: Option<String>) {
        self.remote
            .lock()
            .expect("no test panics while it holds the fake GitHub")
            .withheld = message;
    }

    /// Makes the installation refuse tokens with this permission, or none.
    pub fn ungrant(&self, permission: Option<&'static str>) {
        self.remote
            .lock()
            .expect("no test panics while it holds the fake GitHub")
            .ungranted = permission;
    }

    /// Makes GitHub refuse the next write.
    pub fn refuse_next_write(&self, status: u16, message: impl Into<String>) {
        self.remote
            .lock()
            .expect("no test panics while it holds the fake GitHub")
            .refusal = Some((status, message.into()));
    }

    /// Makes GitHub answer the next `call`, named as in [`Sent::call`], with a rate limit of one minute.
    pub fn limit_next(&self, call: impl Into<String>) {
        let answer = refused(429, "API rate limit exceeded").header("retry-after", "60");
        self.limit(call.into(), answer);
    }

    /// Makes GitHub answer the next GraphQL `call` as it does once a user's points are spent: 200 with an error, and the
    /// time of the `reset` in a header.
    pub fn exhaust_next(&self, call: impl Into<String>, reset: DateTime<Utc>) {
        let answer = ok(json!({"errors": [
            {"type": "RATE_LIMITED", "message": "API rate limit already exceeded for user ID 4002."},
        ]}))
        .header("x-ratelimit-limit", "5000")
        .header("x-ratelimit-remaining", "0")
        .header("x-ratelimit-reset", &reset.timestamp().to_string());
        self.limit(call.into(), answer);
    }

    fn limit(&self, call: String, answer: FakeResponse) {
        self.remote
            .lock()
            .expect("no test panics while it holds the fake GitHub")
            .limited = Some((call, answer));
    }
}

/// The login and ID behind a user token.
fn viewer(token: &str) -> Option<(&'static str, i64)> {
    match token {
        OAUTH_TOKEN | REFRESHED_TOKEN => Some(("octo-oauth", 4001)),
        PERSONAL_TOKEN => Some(("octo-personal", 4002)),
        SECOND_PERSONAL_TOKEN => Some(("octo-second", 4003)),
        _ => None,
    }
}

fn ok(body: Value) -> FakeResponse {
    FakeResponse::default().json(body)
}

fn refused(status: u16, message: &str) -> FakeResponse {
    ok(json!({"message": message})).status(status)
}

fn changed(filename: &str, status: &str) -> Value {
    json!({"filename": filename, "status": status, "additions": 1, "deletions": 0, "patch": "@@ -0,0 +1 @@\n+x"})
}

/// The 101 changed files of [`PULL`], 100 on the first page.
fn files(page: &str) -> Value {
    match page {
        "1" => (0..97)
            .map(|n| changed(&format!("gen/{n}.rs"), "modified"))
            .chain([
                changed("src/cart.rs", "modified"),
                changed("src/new.rs", "added"),
                changed("src/old.rs", "removed"),
            ])
            .collect(),
        "2" => {
            let mut renamed = changed("docs/after.md", "renamed");
            renamed["previous_filename"] = json!("docs/before.md");
            json!([renamed])
        }
        _ => json!([]),
    }
}

/// GitHub's answer to a token refresh: 200 with an error in the body for a wrong client secret.
fn refresh(body: &Value) -> FakeResponse {
    if body["client_id"] != CLIENT_ID
        || body["client_secret"] != CLIENT_SECRET
        || body["refresh_token"] != REFRESH_TOKEN
    {
        return ok(json!({
            "error": "incorrect_client_credentials",
            "error_description": "The client_id and/or client_secret passed are incorrect.",
        }));
    }
    ok(json!({"access_token": REFRESHED_TOKEN, "expires_in": 28800}))
}

/// A REST read below `/repos/{owner}/{name}/`.
fn read(path: &str, query: &str, accept: &str) -> FakeResponse {
    let parameter = |name: &str| {
        query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .find_map(|(key, value)| (key == name).then_some(value))
            .unwrap_or_default()
    };
    if path == format!("pulls/{PULL}") {
        return if accept == "application/vnd.github.diff" {
            FakeResponse::default().body("diff --git a/src/cart.rs b/src/cart.rs\n")
        } else {
            ok(json!({"base": {"sha": BASE_SHA}, "head": {"sha": HEAD_SHA}}))
        };
    }
    if path == format!("pulls/{PULL}/files") {
        return ok(files(parameter("page")));
    }
    if path == format!("commits/{COMMIT_SHA}") {
        return ok(json!({
            "parents": [{"sha": PARENT_SHA}],
            "files": [changed("src/cart.rs", "modified")],
        }));
    }
    // A file's contents name the path and revision they came from.
    match path.strip_prefix("contents/") {
        Some(file) => FakeResponse::default().body(format!("{file}@{}", parameter("ref"))),
        None => refused(404, "Not Found"),
    }
}

impl Remote {
    fn answer(&mut self, request: &Request) -> FakeResponse {
        let Sent { call, bearer, body } = Sent::new(request);
        if call == "POST https://github.com/login/oauth/access_token" {
            return refresh(&body);
        }
        if call == "GET /user" {
            return match viewer(&bearer) {
                Some((login, id)) => ok(json!({
                    "login": login, "id": id, "avatar_url": format!("https://avatars.test/{id}"),
                })),
                None => refused(401, "Bad credentials"),
            };
        }
        if call.ends_with("/installation") {
            return ok(json!({"id": 42}));
        }
        if call == "POST /app/installations/42/access_tokens" {
            if self
                .ungranted
                .is_some_and(|name| body["permissions"].get(name).is_some())
            {
                return refused(422, "The permissions requested are not granted.");
            }
            return ok(json!({
                "token": INSTALLATION_TOKEN,
                "expires_at": (Utc::now() + TimeDelta::minutes(59)).to_rfc3339(),
                "permissions": body["permissions"],
            }))
            .status(201);
        }

        // The Hub reads with the App's token and writes with the user's.
        let graphql = request.url().ends_with("/graphql");
        let app_read = call.starts_with(if graphql { "OrbitInstallation" } else { "GET " });
        let accepted = if app_read {
            bearer == INSTALLATION_TOKEN
        } else {
            viewer(&bearer).is_some()
        };
        if !accepted {
            return refused(401, "Bad credentials");
        }
        if let Some((_, answer)) = self.limited.take_if(|(limited, _)| *limited == call) {
            return answer;
        }
        let full: Value = request.json().unwrap_or(Value::Null);
        let query = full["query"].as_str().unwrap_or_default();
        if (query.starts_with("mutation") || !(graphql || app_read))
            && let Some((status, message)) = self.refusal.take()
        {
            return refused(status, &message);
        }
        if graphql {
            return if app_read {
                self.projection(&call, &body)
            } else {
                self.graphql(query, &body, &bearer)
            };
        }
        let (method, path) = call.split_once(' ').expect("a method and a path");
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let path = path
            .strip_prefix("/repos/")
            .and_then(|path| path.splitn(3, '/').nth(2))
            .unwrap_or_else(|| panic!("the fake GitHub does not know {call}"));
        if app_read {
            read(path, query, request.header("accept").unwrap_or_default())
        } else {
            self.write(method, path, &body)
        }
    }

    /// A REST write below `/repos/{owner}/{name}/`.
    fn write(&mut self, method: &str, path: &str, body: &Value) -> FakeResponse {
        let pull = format!("pulls/{PULL}");
        match (method, path.strip_prefix(&pull).unwrap_or(path)) {
            ("PUT", "/merge") => {
                self.state = "MERGED";
                ok(json!({"sha": BASE_SHA, "merged": true}))
            }
            ("PUT", "/update-branch") => {
                ok(json!({"message": "Updating pull request branch."})).status(202)
            }
            ("PATCH", "") => {
                match body["state"].as_str() {
                    Some("closed") => self.state = "CLOSED",
                    Some("open") => self.state = "OPEN",
                    _ => {}
                }
                if let Some(title) = body["title"].as_str() {
                    self.title = title.to_owned();
                }
                ok(json!({"number": PULL, "title": self.title}))
            }
            ("POST", "/reviews") => ok(json!({"id": 80, "body": body["body"]})),
            ("POST", "issues/12/comments") => {
                ok(json!({"id": 99, "body": body["body"]})).status(201)
            }
            ("DELETE", "git/refs/heads/feat/cart") => FakeResponse::default().status(204),
            _ => panic!("the fake GitHub does not know {method} {path}"),
        }
    }

    /// A GraphQL query or mutation with a user token.
    fn graphql(&mut self, query: &str, variables: &Value, bearer: &str) -> FakeResponse {
        if query.contains("pullRequest(number: $number)") {
            let number = &variables["number"];
            if *number != PULL && *number != FORK_PULL {
                return ok(json!({
                    "data": {"repository": {"pullRequest": null}},
                    "errors": [{"type": "NOT_FOUND", "message": "Could not resolve to a PullRequest."}],
                }));
            }
            let fork = *number == FORK_PULL;
            let head = if fork { "contributor/shop" } else { REPOSITORY };
            let login = viewer(bearer).map(|(login, _)| login);
            return ok(json!({"data": {"viewer": {"login": login}, "repository": {
                "nameWithOwner": self.canonical,
                "pullRequest": {
                    "id": format!("PR_{number}"), "headRefOid": HEAD_SHA, "headRefName": "feat/cart",
                    "isCrossRepository": fork, "headRepository": {"nameWithOwner": head},
                },
            }}}));
        }
        if query.contains("on PullRequestReviewThread") {
            let number = if variables["id"] == THREAD { PULL } else { 99 };
            return ok(json!({"data": {"node": {"pullRequest": {
                "number": number, "repository": {"nameWithOwner": REPOSITORY},
            }}}}));
        }
        // The mutation GitHub runs is the field, whatever the operation is named.
        let runs = |field: &str| query.contains(&format!("{field}(input: {{"));
        let answer = if runs("markPullRequestReadyForReview") {
            self.draft = false;
            json!({"markPullRequestReadyForReview": {"pullRequest": {"isDraft": false}}})
        } else if runs("convertPullRequestToDraft") {
            self.draft = true;
            json!({"convertPullRequestToDraft": {"pullRequest": {"isDraft": true}}})
        } else if runs("addPullRequestReviewThreadReply") {
            json!({"addPullRequestReviewThreadReply": {"comment": {"body": variables["body"]}}})
        } else if runs("unresolveReviewThread") {
            json!({"unresolveReviewThread": {"thread": {"isResolved": false}}})
        } else if runs("resolveReviewThread") {
            json!({"resolveReviewThread": {"thread": {"isResolved": true}}})
        } else if runs("addReaction") {
            json!({"addReaction": {"reaction": {"content": variables["content"]}}})
        } else if runs("removeReaction") {
            json!({"removeReaction": {"reaction": {"content": variables["content"]}}})
        } else if runs("updateIssueComment") {
            json!({"updateIssueComment": {"issueComment": {"body": variables["body"]}}})
        } else {
            panic!("the fake GitHub does not know this operation: {query}")
        };
        ok(json!({"data": answer}))
    }

    /// The App's read of one pull request, or of a repository's open or closed ones.
    fn projection(&self, call: &str, variables: &Value) -> FakeResponse {
        let name = format!(
            "{}/{}",
            variables["owner"].as_str().expect("an owner"),
            variables["name"].as_str().expect("a name")
        );
        let number = if variables["number"] == FORK_PULL {
            FORK_PULL
        } else {
            PULL
        };
        let mut pull = json!({
            "id": format!("PR_{number}"), "number": number, "title": self.title, "state": self.state,
            "isDraft": self.draft, "url": format!("https://github.com/{name}/pull/{number}"),
            "headRefName": "feat/cart", "headRefOid": HEAD_SHA, "baseRefName": "main", "baseRefOid": BASE_SHA,
            "createdAt": "2026-12-24T10:00:00Z", "updatedAt": "2026-12-24T10:00:00Z",
            "isInMergeQueue": self.queued.is_some(),
            "mergeQueueEntry": self.queued.map(|position| json!({"position": position})),
        });
        // GitHub answers a refused field with null and names it in an error.
        let mut errors = Vec::new();
        if let Some(message) = &self.withheld {
            let mut path = vec![json!("repository")];
            if call == "OrbitInstallationPrListPage" {
                path.extend([json!("pullRequests"), json!("nodes"), json!(0)]);
            } else {
                path.push(json!("pullRequest"));
            }
            path.push(json!("mergeQueueEntry"));
            errors.push(json!({"type": "FORBIDDEN", "path": path, "message": message}));
            pull["isInMergeQueue"] = json!(false);
            pull["mergeQueueEntry"] = Value::Null;
        }
        let mut repository = json!({
            "databaseId": if name == REPOSITORY { 501 } else { 502 },
            "nameWithOwner": name,
        });
        match call {
            "OrbitInstallationPrListPage" => {
                let listed = variables["states"]
                    .as_array()
                    .is_some_and(|states| states.contains(&json!(self.state)));
                repository["pullRequests"] = json!({
                    "pageInfo": {"hasNextPage": false},
                    "nodes": if listed { vec![pull] } else { Vec::new() },
                });
            }
            "OrbitInstallationPrSummary"
            | "OrbitInstallationPrDetail"
            | "OrbitInstallationPrActivity" => {
                repository["pullRequest"] = pull;
            }
            _ => panic!("the fake GitHub does not know {call}"),
        }
        let mut answer = json!({"data": {"repository": repository}});
        if !errors.is_empty() {
            answer["errors"] = json!(errors);
        }
        ok(answer)
    }
}
