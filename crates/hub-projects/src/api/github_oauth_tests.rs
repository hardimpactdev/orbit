//! The GitHub auth, grant and PR actor writes over their HTTP routes, and what each one changes for a pull request
//! write, against the shared fake GitHub.

use axum::http::{Method, StatusCode};
use chrono::TimeDelta;
use laravel::Application;
use orbit_hub_test_support::github::{
    CLIENT_ID, CLIENT_SECRET, GitHub, OAUTH_TOKEN, PERSONAL_TOKEN, REFRESH_TOKEN, REFRESHED_TOKEN,
    REJECTED_TOKEN, SECOND_PERSONAL_TOKEN, STALE_CLIENT_SECRET, assert_no_secret, connect_oauth,
    grant_write, project, save_personal_token,
};
use serde_json::{Value, json};

use crate::api::tests::{HubRequests as _, SERVING_NODE, TestState, call, operation_count, state};
use crate::db::{self, github_auth};

/// Calls a route that takes or removes a credential: its answer is never cached and holds no credential.
async fn secret_call(
    s: &TestState,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = s.app.request(method, format!("/api/v1/github/{path}"));
    if let Some(body) = body {
        req = req.json(body);
    }
    let res = req.await;
    let text = res.text();
    assert_no_secret(&text);
    if res.status() == StatusCode::OK {
        assert_eq!(res.header("cache-control"), Some("no-store"), "{path}");
    }
    (
        res.status(),
        serde_json::from_str(&text).unwrap_or(Value::Null),
    )
}

/// Comments on the Project's pull request, the write every credential and grant decides.
async fn comment(s: &TestState, slug: &str) -> (StatusCode, Value) {
    let uri = format!("/api/v1/pull-requests/{slug}/12/comment");
    let (status, res) = call(s, Method::POST, &uri, Some(json!({"body": "Hi"}))).await;
    assert_no_secret(&res.to_string());
    (status, res)
}

/// The tokens of the comments GitHub got since the last call.
fn commenters(github: &GitHub) -> Vec<String> {
    github
        .sent()
        .into_iter()
        .filter(|sent| sent.call == "POST /repos/acme/shop/issues/12/comments")
        .map(|sent| sent.bearer)
        .collect()
}

#[track_caller]
fn assert_refused(answer: &(StatusCode, Value), status: StatusCode, code: &str) {
    assert_eq!(answer.0, status, "{}", answer.1);
    assert_eq!(answer.1["error"]["code"], code, "{}", answer.1);
}

/// The first column of `query`, as the database file holds it.
async fn stored(query: &'static str) -> Vec<String> {
    db::sql(query)
        .unwrap()
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get(0).unwrap())
        .collect()
}

async fn status(s: &TestState) -> Value {
    let (status, mut res) = call(s, Method::GET, "/api/v1/github/oauth/status", None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_no_secret(&res.to_string());
    res["data"].take()
}

#[laravel::test(app = crate::app::testing)]
async fn a_node_grant_opens_and_closes_pull_request_writes(app: Application) {
    let s = state(&app).await;
    let github = GitHub::start().await;
    save_personal_token(PERSONAL_TOKEN).await;
    let uri = format!("/api/v1/github/node-grants/{SERVING_NODE}");
    let denied = (StatusCode::FORBIDDEN, "github.write_denied");

    assert_refused(&comment(&s, "shop").await, denied.0, denied.1);
    for granted in [true, false] {
        let body = json!({"can_write_github": granted});
        let (got, res) = call(&s, Method::PUT, &uri, Some(body)).await;
        assert_eq!(got, StatusCode::OK, "{res}");
        assert_eq!(res["data"]["node"], SERVING_NODE);
        assert_eq!(res["data"]["can_write_github"], granted);
        assert_eq!(status(&s).await["canWrite"], granted);
        let (_, listed) = call(&s, Method::GET, "/api/v1/github/node-grants", None).await;
        assert_eq!(listed["data"]["grants"], json!([res["data"]]));

        let answer = comment(&s, "shop").await;
        if granted {
            assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
            assert_eq!(commenters(&github), [PERSONAL_TOKEN]);
        } else {
            assert_refused(&answer, denied.0, denied.1);
            assert_eq!(github.sent(), []);
        }
    }

    // A grant to another node opens nothing for this one.
    db::insert_node("laptop", "10.44.0.8", &[], chrono::Utc::now())
        .await
        .unwrap();
    let laptop = "/api/v1/github/node-grants/laptop";
    let body = json!({"can_write_github": true});
    let (got, res) = call(&s, Method::PUT, laptop, Some(body)).await;
    assert_eq!(got, StatusCode::OK, "{res}");
    assert_refused(&comment(&s, "shop").await, denied.0, denied.1);
    assert_eq!(operation_count().await, 0);
}

#[laravel::test(app = crate::app::testing)]
async fn personal_auth_is_verified_stored_encrypted_and_replaced(app: Application) {
    let s = state(&app).await;
    let github = GitHub::start().await;
    grant_write(true).await;

    for (token, login, id) in [
        (PERSONAL_TOKEN, "octo-personal", 4002),
        (SECOND_PERSONAL_TOKEN, "octo-second", 4003),
    ] {
        let body = json!({"value": format!(" {token}\n")});
        let (got, res) = secret_call(&s, Method::PUT, "personal-auth", Some(body)).await;
        assert_eq!(got, StatusCode::OK, "{res}");
        assert_eq!(
            res["data"],
            json!({"configured": true, "login": login, "avatarUrl": format!("https://avatars.test/{id}")})
        );
        let sent = github.sent();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!((&*sent[0].call, &*sent[0].bearer), ("GET /user", token));

        let rows = stored("SELECT token FROM github_personal_tokens").await;
        assert_eq!(rows.len(), 1, "a new token replaces the old one");
        assert_no_secret(&rows[0]);
        let record = github_auth::get_personal_token(0).await.unwrap().unwrap();
        assert_eq!(record.token.as_str(), token);
        assert_eq!(record.github_user_id, id);

        assert_eq!(comment(&s, "shop").await.0, StatusCode::OK);
        assert_eq!(commenters(&github), [token]);
    }
    let shown = status(&s).await;
    assert_eq!(shown["personalAuthConfigured"], true);
    assert_eq!(shown["personalLogin"], "octo-second");
    assert_eq!(operation_count().await, 0);
}

#[laravel::test(app = crate::app::testing)]
async fn a_refused_personal_token_is_not_echoed_and_keeps_the_saved_one(app: Application) {
    let s = state(&app).await;
    let github = GitHub::writable().await;
    for (body, code, asked) in [
        (json!({"value": REJECTED_TOKEN}), "github.invalid_auth", 1),
        (json!({"value": "ghp_short"}), "validation.failed", 0),
        (
            json!({"value": REJECTED_TOKEN.repeat(14)}),
            "validation.failed",
            0,
        ),
        // The token arrives where the route expects none.
        (json!({"value": [REJECTED_TOKEN]}), "validation.failed", 0),
        (json!({REJECTED_TOKEN: "x"}), "validation.failed", 0),
    ] {
        let answer = secret_call(&s, Method::PUT, "personal-auth", Some(body)).await;
        assert_refused(&answer, StatusCode::UNPROCESSABLE_ENTITY, code);
        assert!(!answer.1.to_string().contains("ghp_"), "{}", answer.1);
        assert_eq!(github.sent().len(), asked);
    }
    let record = github_auth::get_personal_token(0).await.unwrap().unwrap();
    assert_eq!(record.token.as_str(), PERSONAL_TOKEN);
}

#[laravel::test(app = crate::app::testing)]
async fn the_app_oauth_secret_is_stored_encrypted_and_a_new_one_replaces_it(app: Application) {
    let s = state(&app).await;
    let github = GitHub::start().await;
    grant_write(true).await;
    // An expired token makes the next write refresh it, which GitHub allows only with the App's current secret.
    connect_oauth(TimeDelta::minutes(-1)).await;

    assert_refused(
        &comment(&s, "shop").await,
        StatusCode::CONFLICT,
        "github.oauth_unconfigured",
    );
    assert_eq!(github.sent(), []);
    for (secret, written) in [(STALE_CLIENT_SECRET, false), (CLIENT_SECRET, true)] {
        let body = json!({"client_id": CLIENT_ID, "client_secret": format!(" {secret} ")});
        let (got, res) = secret_call(&s, Method::PUT, "app/oauth", Some(body)).await;
        assert_eq!(got, StatusCode::OK, "{res}");
        assert_eq!(
            res["data"],
            json!({
                "configured": true,
                "client_id": CLIENT_ID,
                "callback_url": "https://hub.orbit/api/v1/github/oauth/callback",
            })
        );
        let rows = stored("SELECT client_secret FROM github_app_oauth").await;
        assert_eq!(rows.len(), 1, "a new secret replaces the old one");
        assert_no_secret(&rows[0]);

        let answer = comment(&s, "shop").await;
        let sent = github.sent();
        assert_eq!(
            sent[0].call,
            "POST https://github.com/login/oauth/access_token"
        );
        assert_eq!(
            sent[0].body,
            json!({
                "client_id": CLIENT_ID,
                "client_secret": secret,
                "grant_type": "refresh_token",
                "refresh_token": REFRESH_TOKEN,
            })
        );
        if written {
            assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
            assert_eq!(sent[1].bearer, REFRESHED_TOKEN);
        } else {
            assert_refused(
                &answer,
                StatusCode::UNAUTHORIZED,
                "github.reconnect_required",
            );
            assert_eq!(sent.len(), 1);
        }
    }
    assert_eq!(status(&s).await["appOauthConfigured"], true);

    for body in [
        json!({"client_id": "", "client_secret": STALE_CLIENT_SECRET}),
        json!({"client_id": "x".repeat(257), "client_secret": STALE_CLIENT_SECRET}),
        json!({"client_id": CLIENT_ID, "client_secret": "short"}),
        json!({"client_id": CLIENT_ID, "client_secret": STALE_CLIENT_SECRET.repeat(20)}),
        json!({"client_id": CLIENT_ID, "client_secret": [STALE_CLIENT_SECRET]}),
        json!({"client_id": CLIENT_ID}),
    ] {
        let answer = secret_call(&s, Method::PUT, "app/oauth", Some(body)).await;
        assert_refused(
            &answer,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        );
    }
    let kept = github_auth::get_app_oauth().await.unwrap().unwrap();
    assert_eq!(kept.client_id, CLIENT_ID);
    assert_eq!(kept.client_secret.as_str(), CLIENT_SECRET);
    assert_eq!(operation_count().await, 0);
}

#[laravel::test(app = crate::app::testing)]
async fn the_pr_actor_picks_the_account_that_writes(app: Application) {
    let s = state(&app).await;
    let github = GitHub::writable().await;
    connect_oauth(TimeDelta::hours(8)).await;
    // The App does not cover this Project's source, so only the personal account can act for it.
    project("docs", "DO", "acme/docs", "gh_cli").await;

    for (actor, token) in [
        ("personal", PERSONAL_TOKEN),
        (" github_app ", OAUTH_TOKEN),
        ("personal", PERSONAL_TOKEN),
    ] {
        let uri = "/api/v1/projects/shop/pr-actor";
        let (got, res) = call(&s, Method::PUT, uri, Some(json!({"pr_actor": actor}))).await;
        assert_eq!(got, StatusCode::OK, "{res}");
        assert_eq!(
            res["data"],
            json!({"project": "shop", "pr_actor": actor.trim()})
        );
        assert_eq!(comment(&s, "shop").await.0, StatusCode::OK);
        assert_eq!(commenters(&github), [token], "{actor}");
    }

    assert_refused(
        &comment(&s, "docs").await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "source.github_app_required",
    );
    let uri = "/api/v1/projects/docs/pr-actor";
    call(&s, Method::PUT, uri, Some(json!({"pr_actor": "personal"}))).await;
    assert_eq!(comment(&s, "docs").await.0, StatusCode::OK);
    let sent = github.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].call, "POST /repos/acme/docs/issues/12/comments");
    assert_eq!(sent[0].bearer, PERSONAL_TOKEN);

    let bot = json!({"pr_actor": "bot"});
    let answer = call(&s, Method::PUT, uri, Some(bot)).await;
    assert_refused(
        &answer,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
    );
    let docs = db::projects::get_project("docs").await.unwrap().unwrap();
    assert_eq!(
        db::projects::project_pr_actor(docs.id).await.unwrap(),
        "personal"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn disconnecting_and_deleting_remove_only_their_own_token(app: Application) {
    let s = state(&app).await;
    let github = GitHub::writable().await;
    connect_oauth(TimeDelta::hours(8)).await;
    let rows = stored(
        "SELECT access_token FROM github_user_tokens UNION ALL SELECT refresh_token FROM github_user_tokens",
    )
    .await;
    assert_eq!(rows.len(), 2);
    rows.iter().for_each(|row| assert_no_secret(row));

    assert_eq!(comment(&s, "shop").await.0, StatusCode::OK);
    assert_eq!(commenters(&github), [OAUTH_TOKEN]);

    // The personal token stays and takes over; a second disconnect finds nothing.
    for disconnected in [true, false] {
        let (got, res) = secret_call(&s, Method::DELETE, "oauth", None).await;
        assert_eq!(got, StatusCode::OK, "{res}");
        assert_eq!(res["data"], json!({"disconnected": disconnected}));
    }
    assert!(github_auth::get_user_token(0).await.unwrap().is_none());
    let shown = status(&s).await;
    assert_eq!(shown["oauthConnected"], false);
    assert_eq!(shown["login"], "octo-personal");
    assert_eq!(comment(&s, "shop").await.0, StatusCode::OK);
    assert_eq!(commenters(&github), [PERSONAL_TOKEN]);

    connect_oauth(TimeDelta::hours(8)).await;
    for removed in [true, false] {
        let (got, res) = secret_call(&s, Method::DELETE, "personal-auth", None).await;
        assert_eq!(got, StatusCode::OK, "{res}");
        assert_eq!(res["data"], json!({"removed": removed}));
    }
    assert!(github_auth::get_personal_token(0).await.unwrap().is_none());
    let shown = status(&s).await;
    assert_eq!(shown["personalAuthConfigured"], false);
    assert_eq!(shown["login"], "octo-oauth");
    assert_eq!(comment(&s, "shop").await.0, StatusCode::OK);
    assert_eq!(commenters(&github), [OAUTH_TOKEN]);

    // Without either token the grant alone writes nothing.
    secret_call(&s, Method::DELETE, "oauth", None).await;
    let shown = status(&s).await;
    assert_eq!(
        (&shown["connected"], &shown["canWrite"]),
        (&json!(false), &json!(false))
    );
    assert_refused(
        &comment(&s, "shop").await,
        StatusCode::UNAUTHORIZED,
        "github.auth_required",
    );
    assert_eq!(github.sent(), []);
    assert_eq!(operation_count().await, 0);
}
