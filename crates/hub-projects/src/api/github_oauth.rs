//! Hub GitHub user OAuth, optional personal GitHub auth (for non-App projects), per-device
//! `can_write_github` grants, and per-project `pr_actor` configuration.
//!
//! Security boundary:
//! - Every route that accepts or returns credentials/authorize URLs is `http_only` +
//!   `Cache-Control: no-store` and blocked from panel `/api/send` relay.
//! - `GET /api/v1/github/oauth/callback` runs under `identify_caller`-only middleware so a
//!   cross-site browser redirect from `github.com` succeeds over WireGuard while still verifying
//!   that the WireGuard caller node & profile match the single-use hashed OAuth state.
//! - `GET /api/v1/github/oauth/status` carries only non-secret connection flags and viewer
//!   metadata (zero credential field names), so panels can read status over `/api/send`.

use axum::{
    Extension,
    extract::{Path, Query},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{TimeDelta, Utc};
use laravel::container::Inject;
use orbit_hub_core::access::Caller;
use serde::Deserialize;
use serde_json::json;

use super::{Api, ApiError, ApiResult, SecretJson, data};
use crate::AppState;
use crate::db::{github_auth, projects};
use crate::github::{
    pull_requests::observe::PrObserver,
    user_auth::{
        LEGACY_OAUTH_CALLBACK_URL, OAUTH_CALLBACK_URL, UserAuthError, build_authorize_url,
        exchange_oauth_code, hash_state, oauth_base_for_api, pkce_s256_challenge, random_urlsafe,
        verify_user_token,
    },
};

/// OAuth PKCE state lifetime (10 minutes).
const OAUTH_STATE_TTL_MINS: i64 = 10;

/// Mounts the `identify_caller`-only OAuth callback route (accepts cross-site browser redirect
/// from `github.com` while still authenticating the WireGuard peer).
pub fn callback_routes(route: &mut Api<'_>) {
    route.get("github:oauth:callback", "/github/oauth/callback", callback);
    route.http_only("github:oauth:callback");
}

/// Mounts admitted WireGuard routes for GitHub OAuth, personal auth, node grants, and project PR actor.
pub fn routes(route: &mut Api<'_>) {
    route.put("github:app:oauth:set", "/github/app/oauth", set_app_oauth);
    route.http_only("github:app:oauth:set");

    route.post("github:oauth:start", "/github/oauth/start", start_oauth);
    route.http_only("github:oauth:start");

    route.get("github:oauth:status", "/github/oauth/status", oauth_status);

    route.delete("github:oauth:disconnect", "/github/oauth", disconnect_oauth);
    route.http_only("github:oauth:disconnect");

    route.put(
        "github:personal-auth:set",
        "/github/personal-auth",
        set_personal_auth,
    );
    route.http_only("github:personal-auth:set");

    route.delete(
        "github:personal-auth:delete",
        "/github/personal-auth",
        delete_personal_auth,
    );
    route.http_only("github:personal-auth:delete");

    route.get(
        "github:node-grant:list",
        "/github/node-grants",
        list_node_grants,
    );
    route.put(
        "github:node-grant:set",
        "/github/node-grants/{node}",
        set_node_grant,
    );

    route.put(
        "project:pr-actor:set",
        "/projects/{project}/pr-actor",
        set_project_pr_actor,
    );
}

/// Resolves the caller's bound Conn profile ID, falling back to `0` (Hub owner default profile)
/// when `ext-conn` has no profile binding yet.
pub async fn caller_profile_id(caller: &Caller) -> ApiResult<i64> {
    Ok(orbit_hub_core::extensions::realtime_profile(&caller.node)
        .await?
        .unwrap_or(0))
}

fn map_auth_error(err: UserAuthError) -> ApiError {
    match err {
        UserAuthError::NotConfigured(msg) => {
            ApiError::new(StatusCode::CONFLICT, "github.oauth_unconfigured", msg)
        }
        UserAuthError::NotConnected(msg) => {
            ApiError::new(StatusCode::UNAUTHORIZED, "github.auth_required", msg)
        }
        UserAuthError::ReconnectRequired(msg) => {
            ApiError::new(StatusCode::UNAUTHORIZED, "github.reconnect_required", msg)
        }
        UserAuthError::InvalidToken(msg) => {
            ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "github.invalid_auth", msg)
        }
        UserAuthError::Unavailable(msg) => {
            ApiError::new(StatusCode::BAD_GATEWAY, "github.unavailable", msg)
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetAppOAuthBody {
    client_id: String,
    client_secret: String,
}

async fn set_app_oauth(SecretJson(body): SecretJson<SetAppOAuthBody>) -> ApiResult<Response> {
    let client_id = body.client_id.trim();
    let client_secret = body.client_secret.trim();
    if client_id.is_empty() || client_id.len() > 256 {
        return Err(ApiError::validation(
            "client_id",
            "client_id must be 1..=256 characters",
        ));
    }
    if client_secret.len() < 8 || client_secret.len() > 512 {
        return Err(ApiError::validation(
            "client_secret",
            "client_secret must be 8..=512 characters",
        ));
    }
    github_auth::set_app_oauth(client_id, client_secret, Utc::now()).await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        data(json!({
            "configured": true,
            "client_id": client_id,
            "callback_url": OAUTH_CALLBACK_URL,
        })),
    )
        .into_response())
}

async fn start_oauth(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
) -> ApiResult<Response> {
    let oauth_cfg = github_auth::get_app_oauth().await?.ok_or_else(|| {
        ApiError::new(
            StatusCode::CONFLICT,
            "github.oauth_unconfigured",
            "GitHub App OAuth client_id and client_secret are not configured on Hub.",
        )
    })?;
    let profile_id = caller_profile_id(&caller).await?;
    let raw_state = random_urlsafe(32).map_err(map_auth_error)?;
    let verifier = random_urlsafe(48).map_err(map_auth_error)?;
    let challenge = pkce_s256_challenge(&verifier);
    let now = Utc::now();
    let expires_at = now + TimeDelta::minutes(OAUTH_STATE_TTL_MINS);
    github_auth::insert_oauth_state(
        &hash_state(&raw_state),
        profile_id,
        &caller.node,
        &verifier,
        OAUTH_CALLBACK_URL,
        expires_at,
        now,
    )
    .await?;
    let oauth_base = oauth_base_for_api(&state.github_api);
    let authorize_url = build_authorize_url(
        &oauth_base,
        &oauth_cfg.client_id,
        &raw_state,
        &challenge,
        OAUTH_CALLBACK_URL,
    );
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        data(json!({
            "authorize_url": authorize_url,
            "expires_at": expires_at.to_rfc3339(),
        })),
    )
        .into_response())
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

async fn callback(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    Query(query): Query<CallbackQuery>,
) -> ApiResult<Response> {
    if let Some(err) = query.error.as_deref().filter(|s| !s.is_empty()) {
        return Ok(html_reply(
            StatusCode::BAD_REQUEST,
            &format!("GitHub authorization was cancelled ({err}). You can close this tab."),
        ));
    }
    let (Some(code), Some(raw_state)) = (
        query.code.as_deref().filter(|s| !s.is_empty()),
        query.state.as_deref().filter(|s| !s.is_empty()),
    ) else {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "github.oauth_invalid",
            "Missing code or state in GitHub OAuth callback.",
        ));
    };
    let now = Utc::now();
    let Some(pending) = github_auth::take_oauth_state(&hash_state(raw_state), now).await? else {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "github.oauth_state_invalid",
            "OAuth state is invalid, expired, or already used. Start again from Conn Settings.",
        ));
    };
    let caller_profile = caller_profile_id(&caller).await?;
    if pending.caller_node != caller.node || pending.profile_id != caller_profile {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "github.oauth_caller_mismatch",
            "OAuth callback must be completed from the same WireGuard device and profile that started it.",
        ));
    }
    let oauth_cfg = github_auth::get_app_oauth().await?.ok_or_else(|| {
        ApiError::new(
            StatusCode::CONFLICT,
            "github.oauth_unconfigured",
            "GitHub App OAuth credentials are not configured on Hub.",
        )
    })?;
    let oauth_base = oauth_base_for_api(&state.github_api);
    let tokens = exchange_oauth_code(
        &oauth_base,
        &oauth_cfg.client_id,
        oauth_cfg.client_secret.as_str(),
        code,
        pending.pkce_verifier.as_str(),
        pending
            .redirect_uri
            .as_deref()
            .unwrap_or(LEGACY_OAUTH_CALLBACK_URL),
        now,
    )
    .await
    .map_err(map_auth_error)?;
    let identity = verify_user_token(&state.github_api, &tokens.access_token)
        .await
        .map_err(map_auth_error)?;
    github_auth::upsert_user_token(&github_auth::NewUserToken {
        profile_id: pending.profile_id,
        github_login: &identity.login,
        github_user_id: identity.user_id,
        avatar_url: identity.avatar_url.as_deref(),
        access_token: &tokens.access_token,
        access_token_expires_at: tokens.access_token_expires_at,
        refresh_token: tokens.refresh_token.as_deref(),
        refresh_token_expires_at: tokens.refresh_token_expires_at,
        expected_generation: None,
        now,
    })
    .await?;

    Ok(html_reply(
        StatusCode::OK,
        &format!(
            "Connected GitHub as @{}. You can close this tab and return to Conn.",
            identity.login
        ),
    ))
}

fn html_reply(status: StatusCode, message: &str) -> Response {
    let escaped = message
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let body = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Orbit GitHub</title></head><body style=\"font-family:-apple-system,system-ui,sans-serif;padding:32px;max-width:480px;margin:0 auto\"><h2>Orbit GitHub</h2><p>{escaped}</p></body></html>"
    );
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        body,
    )
        .into_response()
}

/// Non-secret GitHub auth & write readiness status (relayable via panel `/api/send`).
async fn oauth_status(Extension(caller): Extension<Caller>) -> ApiResult {
    let profile_id = caller_profile_id(&caller).await?;
    let app_oauth_configured = github_auth::get_app_oauth().await?.is_some();
    let user = github_auth::get_user_token(profile_id).await?;
    let personal = github_auth::get_personal_token(profile_id).await?;
    let node_can_write = github_auth::node_can_write_github(&caller.node).await?;

    let connected = user.is_some() || personal.is_some();
    let login = user
        .as_ref()
        .map(|u| u.github_login.clone())
        .or_else(|| personal.as_ref().map(|p| p.github_login.clone()));
    let avatar_url = user
        .as_ref()
        .and_then(|u| u.avatar_url.clone())
        .or_else(|| personal.as_ref().and_then(|p| p.avatar_url.clone()));

    Ok(data(json!({
        "connected": connected,
        "oauthConnected": user.is_some(),
        "personalAuthConfigured": personal.is_some(),
        "appOauthConfigured": app_oauth_configured,
        "login": login,
        "personalLogin": personal.as_ref().map(|p| p.github_login.clone()),
        "avatarUrl": avatar_url,
        "node": caller.node,
        "nodeWriteGranted": node_can_write,
        "canWrite": node_can_write && connected,
    })))
}

async fn disconnect_oauth(Extension(caller): Extension<Caller>) -> ApiResult<Response> {
    let profile_id = caller_profile_id(&caller).await?;
    let removed = github_auth::delete_user_token(profile_id).await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        data(json!({ "disconnected": removed })),
    )
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetPersonalAuthBody {
    value: String,
}

async fn set_personal_auth(
    state: Inject<AppState>,
    observer: Inject<PrObserver>,
    Extension(caller): Extension<Caller>,
    SecretJson(body): SecretJson<SetPersonalAuthBody>,
) -> ApiResult<Response> {
    let raw = body.value.trim();
    if raw.len() < 12 || raw.len() > 512 {
        return Err(ApiError::validation(
            "value",
            "Personal GitHub auth value must be 12..=512 characters.",
        ));
    }
    let identity = verify_user_token(&state.github_api, raw)
        .await
        .map_err(map_auth_error)?;
    let profile_id = caller_profile_id(&caller).await?;
    github_auth::upsert_personal_token(
        profile_id,
        &identity.login,
        identity.user_id,
        identity.avatar_url.as_deref(),
        raw,
        Utc::now(),
    )
    .await?;
    observer.refresh_all();
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        data(json!({
            "configured": true,
            "login": identity.login,
            "avatarUrl": identity.avatar_url,
        })),
    )
        .into_response())
}

async fn delete_personal_auth(Extension(caller): Extension<Caller>) -> ApiResult<Response> {
    let profile_id = caller_profile_id(&caller).await?;
    let removed = github_auth::delete_personal_token(profile_id).await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        data(json!({ "removed": removed })),
    )
        .into_response())
}

async fn list_node_grants() -> ApiResult {
    let grants = github_auth::list_node_grants().await?;
    Ok(data(json!({ "grants": grants })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetNodeGrantBody {
    can_write_github: bool,
}

async fn set_node_grant(
    Path(node): Path<String>,
    axum::Json(body): axum::Json<SetNodeGrantBody>,
) -> ApiResult {
    let exists = crate::db::get_node(&node).await?.is_some();
    if !exists {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("Node '{node}' not found."),
        ));
    }
    let grant =
        github_auth::set_node_write_github(&node, body.can_write_github, Utc::now()).await?;
    Ok(data(grant))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetProjectPrActorBody {
    pr_actor: String,
}

async fn set_project_pr_actor(
    observer: Inject<PrObserver>,
    Path(project_slug): Path<String>,
    axum::Json(body): axum::Json<SetProjectPrActorBody>,
) -> ApiResult {
    let actor = body.pr_actor.trim();
    if actor != "github_app" && actor != "personal" {
        return Err(ApiError::validation(
            "pr_actor",
            "pr_actor must be 'github_app' or 'personal'",
        ));
    }
    let project = projects::get_project(&project_slug).await?.ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("Project '{project_slug}' not found."),
        )
    })?;
    projects::set_project_pr_actor(project.id, actor, Utc::now()).await?;
    observer.refresh_all();
    Ok(data(json!({
        "project": project.slug,
        "pr_actor": actor,
    })))
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use laravel::{Application, http::client};
    use serde_json::{Value, json};

    use crate::api::tests::{call, operation_count, state};
    use crate::db;

    /// Every row the OAuth, personal auth, grant and PR actor routes can write.
    async fn auth_rows() -> i64 {
        db::sql(
            "SELECT (SELECT COUNT(*) FROM github_app_oauth) + (SELECT COUNT(*) FROM github_oauth_states)
                  + (SELECT COUNT(*) FROM github_user_tokens) + (SELECT COUNT(*) FROM github_personal_tokens)
                  + (SELECT COUNT(*) FROM github_node_grants) + (SELECT COUNT(*) FROM projects)",
        )
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap()
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_fresh_hub_answers_every_auth_route_without_a_write_or_an_operation(
        app: Application,
    ) {
        let s = state(&app).await;
        let _http = client::fake().prevent_stray_requests();
        let before = auth_rows().await;
        for (method, path, body, want, expected) in [
            (
                Method::GET,
                "github/oauth/status",
                None,
                StatusCode::OK,
                json!({"connected": false, "oauthConnected": false, "personalAuthConfigured": false,
                       "appOauthConfigured": false, "nodeWriteGranted": false, "canWrite": false}),
            ),
            // The chart and docs/openapi.json answer 409 here.
            (
                Method::POST,
                "github/oauth/start",
                Some(json!({})),
                StatusCode::CONFLICT,
                json!("github.oauth_unconfigured"),
            ),
            (
                Method::GET,
                "github/oauth/callback?code=invalid&state=invalid",
                None,
                StatusCode::BAD_REQUEST,
                json!("github.oauth_state_invalid"),
            ),
            (
                Method::GET,
                "github/oauth/callback",
                None,
                StatusCode::BAD_REQUEST,
                json!("github.oauth_invalid"),
            ),
            (
                Method::PUT,
                "github/app/oauth",
                Some(json!({"client_id": "", "client_secret": ""})),
                StatusCode::UNPROCESSABLE_ENTITY,
                json!("validation.failed"),
            ),
            (
                Method::DELETE,
                "github/oauth",
                None,
                StatusCode::OK,
                json!({"disconnected": false}),
            ),
            (
                Method::PUT,
                "github/personal-auth",
                Some(json!({"value": ""})),
                StatusCode::UNPROCESSABLE_ENTITY,
                json!("validation.failed"),
            ),
            (
                Method::DELETE,
                "github/personal-auth",
                None,
                StatusCode::OK,
                json!({"removed": false}),
            ),
            (
                Method::GET,
                "github/node-grants",
                None,
                StatusCode::OK,
                json!({"grants": []}),
            ),
            (
                Method::PUT,
                "github/node-grants/missing-node",
                Some(json!({"can_write_github": false})),
                StatusCode::NOT_FOUND,
                json!("not_found"),
            ),
            (
                Method::PUT,
                "projects/missing-project/pr-actor",
                Some(json!({"pr_actor": "github_app"})),
                StatusCode::NOT_FOUND,
                json!("not_found"),
            ),
        ] {
            let (status, res) = call(&s, method, &format!("/api/v1/{path}"), body).await;
            assert_eq!(status, want, "{path}: {res}");
            if let Some(fields) = expected.as_object() {
                for (field, value) in fields {
                    assert_eq!(&res["data"][field], value, "{path} {field}: {res}");
                }
            } else {
                assert_eq!(res["error"]["code"], expected, "{path}: {res}");
                assert_eq!(res["data"], Value::Null, "{path}: {res}");
            }
        }
        assert_eq!(auth_rows().await, before);
        assert_eq!(operation_count().await, 0);
    }
}

#[cfg(test)]
#[path = "github_oauth_tests.rs"]
mod route_tests;
