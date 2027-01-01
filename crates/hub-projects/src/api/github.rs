//! The GitHub App family: `github:app:install`, `register`, `callback`, `show`, `sync`, `destroy` and `adopt`, and
//! the App's webhook.
//!
//! Ported from Orbit's `GitHubAppController`, `InstallGitHubAppAction`, `CompleteGitHubAppRegistrationAction`,
//! `ShowGitHubAppAction`, `SyncGitHubAppAction`, `DestroyGitHubAppAction`, `GitHubAppData`, `GitHubAppInstallData`,
//! `GitHubAppManifestPage` and `InstallGitHubAppRequest`. The operator opens `register` and `callback` in a browser,
//! and GitHub calls the webhook.
//! The registration's single-use state and the webhook's HMAC guard these routes outside the WireGuard peer check.

use axum::{
    Json,
    body::Bytes,
    extract::{Query, rejection::QueryRejection},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, TimeDelta, Utc};
use laravel::container::Inject;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{ApiError, ApiResult, data};
use crate::AppState;
use crate::db::github::{self as gdb, App, Registration};
use crate::github::{self, Credentials, GitHubError, user_auth::OAUTH_CALLBACK_URL};

mod actions_hints;
mod deploy_events;
mod merge_events;
pub(crate) mod pr_hints;
mod webhook_management;

use webhook_management::refresh_webhook_events;
pub use webhook_management::{catchup_webhooks, observe_webhook_events, spawn_webhook_catchup};

/// How long a registration waits for GitHub's redirect: GitHub's one-time code is good for an hour.
const REGISTRATION_LIFETIME: TimeDelta = TimeDelta::hours(1);

/// An installation list older than this reads as `stale`.
const CURRENT_FOR: TimeDelta = TimeDelta::minutes(5);

/// Environment variable configuring the public homepage URL advertised in the GitHub App manifest.
pub const ENV_PUBLIC_URL: &str = "ORBIT_PUBLIC_URL";

/// Fallback homepage URL advertised in the GitHub App manifest when [`ENV_PUBLIC_URL`] is unset
/// and the registration's `hub_url` is not a public HTTPS URL.
const DEFAULT_HOMEPAGE: &str = "https://hardimpact.dev";

fn app_homepage(r: &Registration) -> String {
    if let Ok(raw) = std::env::var(ENV_PUBLIC_URL)
        && let Some(valid) = base_url(raw.trim(), true)
    {
        return valid;
    }
    if let Some(valid) = base_url(&r.hub_url, true) {
        return valid;
    }
    DEFAULT_HOMEPAGE.to_owned()
}

/// The routes behind WireGuard caller admission.
pub fn routes(route: &mut super::Api<'_>) {
    route.post("github:app:install", "/github/app/install", install);
    route.post("github:app:adopt", "/github/app/adopt", adopt);
    route.http_only("github:app:adopt");
    route.get("github:app:show", "/github/app", show);
    route.post("github:app:sync", "/github/app/sync", sync);
    route.delete("github:app:destroy", "/github/app", destroy);
    route.put(
        "github:app:webhook:set",
        "/github/app/webhook",
        webhook_management::set,
    );
    route.http_only("github:app:webhook:set");
    route.delete(
        "github:app:webhook:delete",
        "/github/app/webhook",
        webhook_management::delete,
    );
    route.post(
        "github:app:webhook:catchup",
        "/github/app/webhook/catchup",
        webhook_management::catchup,
    );
}

/// The routes whose browser state, webhook signature, or OIDC JWT identifies the caller.
pub fn public_routes(route: &mut super::Api<'_>) {
    route.get("github:app:register", "/github/app/register", register);
    route.get("github:app:callback", "/github/app/callback", callback);
    route.post("github:webhook", "/github/webhook", webhook);
    route.post(
        "ci:runner-lease",
        "/ci/runner-lease",
        super::ci_runner_lease::lease,
    );
    route.http_only("github:app:register");
    route.http_only("github:app:callback");
    route.http_only("github:webhook");
    route.http_only("ci:runner-lease");
}

fn github_error(err: GitHubError) -> ApiError {
    match err {
        GitHubError::Missing => app_missing(),
        GitHubError::Key => ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "github.key_invalid",
            "the stored GitHub App key is not a usable RSA key",
        ),
        GitHubError::NotInstalled => ApiError::new(
            StatusCode::CONFLICT,
            "github.not_installed",
            "the GitHub App is not installed on the repository",
        ),
        GitHubError::Invalid(what) => ApiError::validation(what, format!("invalid {what}")),
        GitHubError::Unavailable => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "github.unavailable",
            "the Hub could not read the App from GitHub",
        ),
    }
}

fn app_missing() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "github.app_missing",
        "the Hub has no GitHub App; run github:app:install",
    )
}

fn registration_invalid(message: &str) -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "github.registration_invalid",
        message,
    )
}

/// The GitHub page where the owner deletes the App registration.
fn settings_url(identity: &gdb::Identity) -> String {
    match identity.owner_type {
        gdb::OwnerType::Organization => format!(
            "https://github.com/organizations/{}/settings/apps/{}",
            identity.owner, identity.slug
        ),
        gdb::OwnerType::User => format!("https://github.com/settings/apps/{}", identity.slug),
    }
}

fn install_url(identity: &gdb::Identity) -> String {
    format!(
        "https://github.com/apps/{}/installations/new",
        identity.slug
    )
}

/// `unknown` before the first sync, then `current` for five minutes and `stale` after.
fn installations_status(observed_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> &'static str {
    match observed_at {
        None => "unknown",
        Some(t) if t > now - CURRENT_FOR => "current",
        Some(_) => "stale",
    }
}

fn observed(t: Option<DateTime<Utc>>) -> Value {
    t.map_or(Value::Null, |t| {
        json!(t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    })
}

/// The public view `show`, `sync`, `adopt` and `callback` answer with. It never holds the key, the webhook secret or a
/// token.
fn view(app: Option<&App>, now: DateTime<Utc>) -> Value {
    let Some(app) = app else {
        return json!({
            "status": "pending",
            "name": null, "slug": null, "app_id": null, "owner": null, "url": null, "settings_url": null,
            "webhook_configured": false,
            "events": null, "webhook_events_ok": false, "missing_events": gdb::APP_EVENTS,
            "webhook_domain": null, "webhook_url": null, "webhook_route_id": null,
            "installations": [], "installations_status": "unknown", "observed_at": null,
        });
    };
    let id = &app.identity;
    let missing = gdb::missing_events(app.webhook_events.as_deref(), gdb::APP_EVENTS);
    json!({
        "status": "registered",
        "name": id.name,
        "slug": id.slug,
        "app_id": id.app_id,
        "owner": id.owner,
        "url": id.url,
        "settings_url": settings_url(id),
        "webhook_configured": app.webhook_secret.is_some(),
        "events": app.webhook_events,
        "webhook_events_ok": missing.is_empty(),
        "missing_events": missing,
        "webhook_domain": app.webhook_domain.as_deref(),
        "webhook_url": app.webhook_domain.as_deref().map(webhook_management::webhook_url),
        "webhook_route_id": app.webhook_route_id,
        "installations": app.installations.clone().unwrap_or_default(),
        "installations_status": installations_status(app.observed_at, now),
        "observed_at": observed(app.observed_at),
    })
}

/// [`view`] with the Actions observation summary and centralized GitHub API quota/caller snapshot.
async fn app_view(app: Option<&App>, now: DateTime<Utc>) -> ApiResult<Value> {
    let mut view = view(app, now);
    view["actions_observation"] = actions_observation().await?;
    view["github_api"] = serde_json::to_value(
        orbit_github_api::GitHubApi::resolve_current()
            .await
            .snapshot(),
    )
    .unwrap_or(Value::Null);
    Ok(view)
}

/// Per source: its state, its last complete reconciliation, its active attempts and its last refusal code.
async fn actions_observation() -> ApiResult<Value> {
    let sources = crate::db::actions::summaries().await?;
    Ok(Value::Array(
        sources
            .into_iter()
            .map(|s| {
                json!({
                    "repository_id": s.repository_id,
                    "installation_id": s.installation_id,
                    "state": s.state.as_str(),
                    "last_reconciled_at": observed(s.last_reconciled_at),
                    "active_attempts": s.active_attempts,
                    "last_refusal_code": s.last_refusal_code,
                })
            })
            .collect(),
    ))
}

async fn stored_app() -> ApiResult<Option<App>> {
    Ok(gdb::app().await?)
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallBody {
    name: Option<String>,
    owner: Option<String>,
    hub_url: Option<String>,
    webhook_url: Option<String>,
}

/// Orbit's App name rule: 1-34 letters, digits, spaces, `.`, `_` or `-`, starting and ending with a letter or digit.
fn valid_name(name: &str) -> bool {
    let b = name.as_bytes();
    (1..=34).contains(&b.len())
        && b.first().is_some_and(u8::is_ascii_alphanumeric)
        && b.last().is_some_and(u8::is_ascii_alphanumeric)
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b' ' | b'.' | b'_' | b'-'))
}

/// A GitHub organization login: 1-39 letters, digits or `-`, starting and ending with a letter or digit.
fn valid_owner(owner: &str) -> bool {
    let b = owner.as_bytes();
    (1..=39).contains(&b.len())
        && b.first().is_some_and(u8::is_ascii_alphanumeric)
        && b.last().is_some_and(u8::is_ascii_alphanumeric)
        && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'-')
}

/// An absolute http(s) URL with a host and no query, fragment or credentials, without its trailing `/`.
fn base_url(url: &str, https_only: bool) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| (!https_only).then(|| url.strip_prefix("http://")).flatten())?;
    let host = rest.split('/').next().unwrap_or_default();
    let ok = !host.is_empty()
        && url.len() <= 2048
        && !url.contains(|c: char| {
            c.is_whitespace() || c.is_control() || matches!(c, '?' | '#' | '@' | '"' | '<' | '>')
        });
    ok.then(|| url.trim_end_matches('/').to_owned())
}

/// The address the caller reached the Hub at, which the operator's browser reaches it at too.
fn request_url(headers: &HeaderMap) -> Option<String> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    let scheme = match headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
    {
        Some("https") => "https",
        _ => "http",
    };
    base_url(&format!("{scheme}://{host}"), false)
}

fn state_hash(state: &str) -> String {
    data_encoding::HEXLOWER.encode(&Sha256::digest(state.as_bytes()))
}

/// `github:app:install`: without an App, starts a registration and answers the Hub page that sends the manifest to
/// GitHub; with one, answers the App's install page and the accounts that had installed it when the step was issued.
async fn install(headers: HeaderMap, body: Bytes) -> ApiResult {
    let body: InstallBody = if body.is_empty() {
        InstallBody::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| ApiError::validation("body", e.to_string()))?
    };
    Ok(data(install_data(body, request_url(&headers)).await?))
}

/// `github:app:install`'s answer. `reached_at` is the address the caller reached the Hub at, the registration's
/// default `hub_url`.
pub async fn install_data(body: InstallBody, reached_at: Option<String>) -> ApiResult<Value> {
    let now = Utc::now();
    if let Some(app) = stored_app().await? {
        let state = laravel::container::resolve::<AppState>().await?;
        let credentials =
            Credentials::new(app.identity.app_id, app.private_key.as_str().to_owned());
        refresh_webhook_events(&state, &credentials).await;
        let view = view(Some(&app), now);
        let accounts: Vec<&str> = app
            .installations
            .iter()
            .flatten()
            .map(|i| i.account.as_str())
            .collect();
        return Ok(json!({
            "step": "install",
            "url": install_url(&app.identity),
            "accounts": accounts,
            "accounts_status": view["installations_status"],
            "observed_at": view["observed_at"],
        }));
    }
    let name = body.name.unwrap_or_else(|| "orbit".into());
    if !valid_name(&name) {
        return Err(ApiError::validation(
            "name",
            "name must be 1-34 letters, digits, spaces, '.', '_' or '-', starting and ending with a letter or digit",
        ));
    }
    if let Some(owner) = &body.owner
        && !valid_owner(owner)
    {
        return Err(ApiError::validation(
            "owner",
            "owner must be a GitHub organization login",
        ));
    }
    let hub_url = match &body.hub_url {
        Some(url) => base_url(url, false).ok_or_else(|| {
            ApiError::validation("hub_url", "hub_url must be an http or https URL")
        })?,
        None => reached_at.ok_or_else(|| {
            ApiError::validation("hub_url", "the request has no usable Host; pass hub_url")
        })?,
    };
    let webhook_url = body
        .webhook_url
        .as_deref()
        .map(|url| {
            base_url(url, true).ok_or_else(|| {
                ApiError::validation("webhook_url", "webhook_url must be an https URL")
            })
        })
        .transpose()?;
    let state = crate::secret::random(64).map_err(|err| {
        tracing::error!(%err, "random state");
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "no random source",
        )
    })?;
    gdb::begin_registration(&Registration {
        state_hash: state_hash(&state),
        name,
        owner: body.owner,
        hub_url: hub_url.clone(),
        webhook_url,
        expires_at: now + REGISTRATION_LIFETIME,
    })
    .await?;
    Ok(json!({
        "step": "register",
        "url": format!("{hub_url}/api/v1/github/app/register?state={state}"),
        "accounts": [],
        "accounts_status": "unknown",
        "observed_at": null,
    }))
}

#[derive(Debug, Deserialize)]
struct StateQuery {
    state: Option<String>,
    code: Option<String>,
}

/// The OAuth callback URLs the App accepts: at the address it is registered from, and at the Hub's private name, which
/// `github:oauth:start` sends the browser back to whatever that address is.
fn callback_urls(r: &Registration) -> Vec<String> {
    let mut urls = vec![format!("{}/api/v1/github/oauth/callback", r.hub_url)];
    if urls[0] != OAUTH_CALLBACK_URL {
        urls.push(OAUTH_CALLBACK_URL.to_owned());
    }
    urls
}

/// The App manifest: read access for clones and deployments, write access for task pull requests and one rerun of their
/// unrelated failed jobs, a public App other
/// accounts can install, and the webhook and its subscriptions when the registration names one.
fn manifest(r: &Registration) -> Value {
    let mut manifest = json!({
        "name": r.name,
        "url": app_homepage(r),
        "description": "Lets this Orbit Hub read repositories for clones and deployments.",
        "redirect_url": format!("{}/api/v1/github/app/callback", r.hub_url),
        "callback_urls": callback_urls(r),
        "public": true,
        "default_permissions": {
            "actions": "write",
            "administration": "write",
            "checks": "read",
            "contents": "write",
            "merge_queues": "read",
            "metadata": "read",
            "pull_requests": "write",
            "statuses": "read",
            "workflows": "write",
        },
    });
    if let Some(url) = &r.webhook_url {
        manifest["hook_attributes"] = json!({"url": url, "active": true});
        manifest["default_permissions"]["issues"] = json!("read");
        manifest["default_events"] = json!(gdb::APP_EVENTS);
    }
    manifest
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn manifest_page(r: &Registration, state: &str) -> String {
    let base = match &r.owner {
        Some(owner) => format!("https://github.com/organizations/{owner}/settings/apps/new"),
        None => "https://github.com/settings/apps/new".into(),
    };
    let action = html_escape(&format!("{base}?state={state}"));
    let manifest = html_escape(&manifest(r).to_string());
    format!(
        r#"<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Register the Orbit GitHub App</title></head>
<body>
<form id="manifest" action="{action}" method="post">
<input type="hidden" name="manifest" value="{manifest}">
<p>Orbit sends the App definition to GitHub. Confirm it there.</p>
<button type="submit">Continue to GitHub</button>
</form>
<script>document.getElementById('manifest').submit();</script>
</body>
</html>
"#
    )
}

/// The browser's state, when it is the pending registration's: hashed, compared in constant time, not expired.
async fn pending(state: &str, now: DateTime<Utc>) -> ApiResult<Option<Registration>> {
    let Some(r) = gdb::registration().await? else {
        return Ok(None);
    };
    let matches = r.expires_at > now
        && super::constant_time_eq(r.state_hash.as_bytes(), state_hash(state).as_bytes());
    Ok(matches.then_some(r))
}

/// `github:app:register`: the page that posts the App manifest from the operator's browser to GitHub.
async fn register(query: Result<Query<StateQuery>, QueryRejection>) -> ApiResult<Response> {
    let Query(q) = query?;
    let invalid = || {
        registration_invalid(
            "the request does not match a pending GitHub App registration; run github:app:install again",
        )
    };
    let state = q.state.filter(|s| !s.is_empty()).ok_or_else(invalid)?;
    if stored_app().await?.is_some() {
        return Err(invalid());
    }
    let r = pending(&state, Utc::now()).await?.ok_or_else(invalid)?;
    Ok((
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        manifest_page(&r, &state),
    )
        .into_response())
}

/// `github:app:callback`: GitHub's redirect after the operator confirmed the App. The Hub consumes the
/// registration once, exchanges the one-time code itself and stores the key and webhook secret encrypted; neither
/// leaves the Hub.
async fn callback(
    state: Inject<AppState>,
    query: Result<Query<StateQuery>, QueryRejection>,
) -> ApiResult<Response> {
    let Query(q) = query?;
    let invalid =
        || registration_invalid("the redirect does not match an unused GitHub App registration");
    let (Some(given), Some(code)) = (q.state, q.code) else {
        return Err(invalid());
    };
    if !github::valid_code(&code) {
        return Err(invalid());
    }
    // A state is good for one exchange; a retried redirect starts over with github:app:install.
    gdb::take_registration(&state_hash(&given), Utc::now())
        .await?
        .ok_or_else(invalid)?;
    let registered = github::convert_manifest(&state.github_api, &code)
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "github.registration_failed",
                "GitHub refused to exchange the one-time code; run github:app:install again",
            )
        })?;
    let stored = gdb::insert_app(
        &registered.identity,
        &registered.private_key,
        registered.webhook_secret.as_deref(),
        registered.events.as_deref(),
        Utc::now(),
    )
    .await?;
    if !stored {
        return Err(registration_invalid("the Hub already has a GitHub App"));
    }
    if let (Some(client_id), Some(client_secret)) = (
        registered.client_id.as_deref(),
        registered.client_secret.as_deref(),
    ) {
        let _ = crate::db::github_auth::set_app_oauth(client_id, client_secret, Utc::now()).await;
    }
    let app = stored_app().await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        data(app_view(app.as_ref(), Utc::now()).await?),
    )
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdoptBody {
    app_id: i64,
    private_key: String,
    webhook_secret: Option<String>,
}

/// A webhook secret as an operator sets it on GitHub: 16-256 printable characters without spaces.
fn valid_webhook_secret(s: &str) -> bool {
    (16..=256).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic())
}

/// `github:app:adopt`: takes over an App that already exists with its current key, without rotating it. The Hub
/// signs a JWT with the key and reads the App from GitHub (`GET /app`), so only a key GitHub accepts for that App ID is
/// stored. The answer is `show`'s; run `github:app:sync` for the installations.
async fn adopt(
    state: Inject<AppState>,
    crate::api::SecretJson(body): crate::api::SecretJson<AdoptBody>,
) -> ApiResult {
    if body.app_id <= 0 {
        return Err(ApiError::validation(
            "app_id",
            "app_id must be a positive App ID",
        ));
    }
    if github::rsa_key(&body.private_key).is_none() {
        return Err(ApiError::validation(
            "private_key",
            "private_key must be the App's RSA private key in PEM",
        ));
    }
    if let Some(secret) = &body.webhook_secret
        && !valid_webhook_secret(secret)
    {
        return Err(ApiError::validation(
            "webhook_secret",
            "webhook_secret must be 16-256 printable characters without spaces",
        ));
    }
    if stored_app().await?.is_some() {
        return Err(ApiError::conflict(
            "github.app_exists",
            "the Hub already has a GitHub App; run github:app:destroy first",
        ));
    }
    let credentials = Credentials::new(body.app_id, body.private_key);
    let observed = github::app_identity(&state.github_api, &credentials)
        .await
        .map_err(github_error)?;
    let key = credentials.into_key();
    if !gdb::insert_app(
        &observed.identity,
        &key,
        body.webhook_secret.as_deref(),
        observed.events.as_deref(),
        Utc::now(),
    )
    .await?
    {
        return Err(ApiError::conflict(
            "github.app_exists",
            "the Hub already has a GitHub App; run github:app:destroy first",
        ));
    }
    Ok(data(
        app_view(stored_app().await?.as_ref(), Utc::now()).await?,
    ))
}

/// `github:app:show`: the stored public state; `pending` while a registration waits for GitHub's redirect.
async fn show() -> ApiResult {
    Ok(data(show_data().await?))
}

pub async fn show_data() -> ApiResult<Value> {
    let app = stored_app().await?;
    if app.is_none() && gdb::registration().await?.is_none() {
        return Err(app_missing());
    }
    app_view(app.as_ref(), Utc::now()).await
}

/// Reads the App's installations from GitHub and stores them. The last list stays when GitHub fails.
async fn refresh(state: &AppState) -> Result<usize, ApiError> {
    // Repository membership can change even when the list of installation IDs stays the same.
    github::read_cache::resolve()
        .await
        .map_err(github_error)?
        .clear();
    let credentials = Credentials::stored().await.map_err(github_error)?;
    let installations = github::installations(&state.github_api, &credentials)
        .await
        .map_err(github_error)?;
    gdb::observe(credentials.app_id, &installations, Utc::now()).await?;
    Ok(installations.len())
}

/// `github:app:sync`: reads the installations now and answers like `show`.
async fn sync(state: Inject<AppState>) -> ApiResult {
    Ok(data(sync_data(&state).await?))
}

pub async fn sync_data(state: &AppState) -> ApiResult<Value> {
    let credentials = Credentials::stored().await.map_err(github_error)?;
    let (installations, ()) =
        tokio::join!(refresh(state), refresh_webhook_events(state, &credentials));
    installations?;
    app_view(stored_app().await?.as_ref(), Utc::now()).await
}

/// `github:app:destroy`: deletes the App's identity, key, webhook secret and installation list from the Hub.
/// GitHub offers no API that deletes an App registration, so the answer carries the page where the owner deletes it.
async fn destroy(state: Inject<AppState>) -> ApiResult {
    Ok(data(destroy_data(&state).await?))
}

pub async fn destroy_data(state: &AppState) -> ApiResult<Value> {
    let _claim = webhook_management::configure_claim(state)?;
    let app = stored_app().await?.ok_or_else(app_missing)?;
    if app.webhook_route_id.is_some() || state.hooks.destroy_github_webhook_routes.is_some() {
        webhook_management::destroy_routes(state, orbit_hub_core::state::GitHubWebhookCleanup::All)
            .await?;
    }
    let mut app = gdb::delete_app().await?.ok_or_else(app_missing)?;
    let _ = crate::db::github_auth::delete_app_oauth().await;
    app.webhook_secret = None;
    app.webhook_domain = None;
    app.webhook_route_id = None;
    github::read_cache::resolve()
        .await
        .map_err(github_error)?
        .clear();
    let mut view = app_view(Some(&app), Utc::now()).await?;
    view["installations"] = json!([]);
    view["installations_status"] = json!("unknown");
    view["observed_at"] = Value::Null;
    Ok(view)
}

/// The events that change the App's installations.
const INSTALLATION_EVENTS: [&str; 3] = [
    "installation",
    "installation_repositories",
    "installation_target",
];

/// The App's webhook. Every delivery must carry `X-Hub-Signature-256` under the stored webhook secret. Installation
/// events refresh the installations, `ping` is answered, and task PR events can start merges or fix-ups. A handled
/// `check_run`, `check_suite` or `push` then hints Actions observation to re-read its head.
async fn webhook(state: Inject<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult<Response> {
    let secret = stored_app()
        .await?
        .and_then(|app| app.webhook_secret)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "github.webhook_unconfigured",
                "the Hub has no GitHub App webhook secret",
            )
        })?;
    let signature = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok());
    if !github::signature_valid(secret.as_str().as_bytes(), &body, signature) {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "github.signature_invalid",
            "the delivery's signature does not match the webhook secret",
        ));
    }
    let event = headers
        .get("x-github-event")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    if event == "ping" {
        return Ok(data(json!({"event": event, "handled": "pong"})).into_response());
    }
    let guid = headers
        .get("x-github-delivery")
        .and_then(|value| value.to_str().ok())
        .filter(|guid| !guid.trim().is_empty());
    let _delivery = if let Some(guid) = guid {
        use crate::locks::{Key, ResourceKind};
        let claim = state
            .locks
            .claim([Key::new(ResourceKind::GitHubDelivery, guid)], None)
            .await
            .map_err(|_| ApiError::from_status(StatusCode::INTERNAL_SERVER_ERROR))?;
        if gdb::has_delivery(guid).await? {
            return Ok(data(json!({"event": event, "handled": "duplicate"})).into_response());
        }
        Some(claim)
    } else {
        None
    };
    // First, so that nothing that follows still takes a source for public that is not. GitHub's record of a failure is where an
    // operator sends it again.
    crate::db::source_visibility::learn(&body).await?;
    if event == "push" {
        crate::db::branch_heads::learn_push(&body).await?;
    }
    let response = handle_delivery(&state, &event, &body).await?;
    if let Some(guid) = guid {
        gdb::record_delivery(guid, None, &event, Utc::now()).await?;
    }
    // Only after the delivery's own reactions and its record; it never changes the reply.
    actions_hints::send(&event, &body).await;
    pr_hints::send(&event, &body).await;
    Ok(response)
}

async fn handle_delivery(state: &AppState, event: &str, body: &[u8]) -> ApiResult<Response> {
    if event == "github_app_authorization" {
        if let Ok(payload) = serde_json::from_slice::<Value>(body)
            && payload.get("action").and_then(Value::as_str) == Some("revoked")
            && let Some(user_id) = payload
                .get("sender")
                .and_then(|s| s.get("id"))
                .and_then(Value::as_i64)
        {
            let _ = crate::db::github_auth::delete_user_token_by_github_user_id(user_id).await;
        }
        return Ok(data(json!({"event": event, "handled": "revoked"})).into_response());
    }
    if INSTALLATION_EVENTS.contains(&event) {
        let count = refresh(state).await?;
        pr_hints::purge_after_installation_sync().await;
        return Ok(
            data(json!({"event": event, "handled": "synced", "installations": count}))
                .into_response(),
        );
    }
    let deployments = async {
        match (
            state.hooks.github_webhook,
            deploy_events::parse(event, body),
        ) {
            (Some(notify), Some(signal)) => notify(signal).await,
            _ => Ok(false),
        }
    };
    let (merges, deployments) = tokio::join!(merge_events::handle(event, body), deployments);
    let scheduled = (merges? > 0) | deployments?;
    let handled = if scheduled { "scheduled" } else { "ignored" };
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"data": {"event": event, "handled": handled}})),
    )
        .into_response())
}

#[cfg(test)]
#[path = "github_tests.rs"]
mod tests;
