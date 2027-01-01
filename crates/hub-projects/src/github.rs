//! The Hub's GitHub App: the App JWT it signs with the stored key, the calls that register, identify and list
//! the App's installations, repository-scoped read tokens, the Required check on a commit, and webhook signatures.
//!
//! Ported from Orbit's `HttpGitHubAppManagement`, `HttpGitHubApi` (installation, scoped tokens, check runs),
//! `RequiredCheckState` and the Rust Hub's `github_app.rs` (the RS256 JWT and the read-token check). The key, the
//! JWT and every installation token stay in the Hub's memory: no log line, error or answer carries them.

pub mod actions;
pub mod checks;
pub mod credentials;
pub mod git_push;
pub mod inventory;
pub mod oidc;
pub mod pull_requests;
pub mod read_cache;
pub mod release;
pub mod repository;
pub mod runners;
pub mod scaleset;
pub mod task_pr;
pub mod user_auth;
pub mod webhooks;

pub mod token;

pub use repository::Repository;
pub use token::{Access, source_token};

#[cfg(test)]
pub mod tests;

use std::collections::BTreeMap;

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use laravel::http::client::{
    self, PendingRequest,
    reqwest::{StatusCode, header::HeaderMap},
};
use laravel::time::ToSpan;
use serde_json::{Value, json};
use sha2::Sha256;

use crate::db::github::{self as gdb, Identity, Installation, OwnerType, RepositorySelection};

/// GitHub's REST API, unless `ORBIT_GITHUB_API_URL` names another (a GitHub Enterprise host, or a recorded fixture).
pub use orbit_hub_core::state::DEFAULT_GITHUB_API as DEFAULT_API;

/// The most a GitHub answer may be before the Hub reads it as a failure.
pub(crate) const BODY_LIMIT: usize = 2 * 1024 * 1024;
pub(crate) const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
pub(crate) const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Installations and check runs per page, GitHub's largest page.
const PAGE_SIZE: usize = 100;

/// Pages of installations or check runs read before the Hub gives up.
const PAGES: usize = 10;

/// Why a GitHub App call failed. None of them carries a key, a token or GitHub's own text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitHubError {
    /// The Hub has no GitHub App.
    Missing,
    /// The stored App key does not read as an RSA key, so no JWT can be signed.
    Key,
    /// The App is not installed on the repository.
    NotInstalled,
    /// An argument is malformed (a SHA, a check name or a repository).
    Invalid(&'static str),
    /// GitHub could not be reached, refused, or answered with something the Hub does not accept.
    Unavailable,
}

impl std::fmt::Display for GitHubError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("the Hub has no GitHub App"),
            Self::Key => f.write_str("the stored GitHub App key is not a usable RSA key"),
            Self::NotInstalled => f.write_str("the GitHub App is not installed on the repository"),
            Self::Invalid(what) => write!(f, "invalid {what}"),
            Self::Unavailable => f.write_str("GitHub did not give a usable answer"),
        }
    }
}

impl std::error::Error for GitHubError {}

pub type Result<T> = std::result::Result<T, GitHubError>;

/// Gives an acknowledged webhook's in-flight source read one chance to recover.
/// An idle worker never retries on a timer.
pub async fn retry_webhook_read<T, E, F>(
    mut read: impl FnMut() -> F,
    retryable: impl FnOnce(&E) -> bool,
) -> std::result::Result<T, E>
where
    F: Future<Output = std::result::Result<T, E>>,
{
    let first = read().await;
    if first.as_ref().is_err_and(retryable) {
        let at = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        tokio::time::sleep_until(at).await;
        return read().await;
    }
    first
}

/// The App ID and key the Hub signs with, read from the store. The key never leaves this value.
pub struct Credentials {
    pub app_id: i64,
    private_key: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("app_id", &self.app_id)
            .finish_non_exhaustive()
    }
}

impl Credentials {
    pub fn new(app_id: i64, private_key: String) -> Self {
        Self {
            app_id,
            private_key,
        }
    }

    /// The key, handed over to be stored.
    pub fn into_key(self) -> String {
        self.private_key
    }

    /// The stored App's credentials.
    pub async fn stored() -> Result<Self> {
        let app = gdb::app()
            .await
            .map_err(|err| {
                tracing::error!(%err, "read the GitHub App");
                GitHubError::Unavailable
            })?
            .ok_or(GitHubError::Missing)?;
        Ok(Self::new(app.identity.app_id, app.private_key.into_inner()))
    }

    /// A fresh App JWT, valid for nine minutes and backdated one for clock skew, explicitly bound
    /// to this App's quota scope in the shared [`orbit_github_api::GitHubApi`] ledger.
    pub async fn jwt(&self) -> Result<String> {
        self.jwt_at(Utc::now().timestamp()).await
    }

    async fn jwt_at(&self, now: i64) -> Result<String> {
        let jwt = app_jwt(self.app_id, &self.private_key, now)?;
        orbit_github_api::GitHubApi::resolve_current()
            .await
            .bind_token_app(&jwt, self.app_id);
        Ok(jwt)
    }
}

/// An RS256 App JWT for App `app_id` at Unix time `now`: issued a minute back, expiring nine minutes on (GitHub's limit
/// is ten). The key is PKCS#1 (`BEGIN RSA PRIVATE KEY`, as GitHub hands it out) or PKCS#8.
pub fn app_jwt(app_id: i64, pem: &str, now: i64) -> Result<String> {
    use ring::signature::RSA_PKCS1_SHA256;
    let key = rsa_key(pem).ok_or(GitHubError::Key)?;
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#),
        URL_SAFE_NO_PAD.encode(
            json!({"iat": now - 60, "exp": now + 540, "iss": app_id.to_string()}).to_string()
        )
    );
    let mut signature = vec![0; key.public().modulus_len()];
    key.sign(
        &RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        input.as_bytes(),
        &mut signature,
    )
    .map_err(|_| GitHubError::Key)?;
    Ok(format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

/// The RSA key in `pem`, PKCS#1 or PKCS#8.
pub fn rsa_key(pem: &str) -> Option<ring::signature::RsaKeyPair> {
    use ring::signature::RsaKeyPair;
    const PKCS1: (&str, &str) = (
        "-----BEGIN RSA PRIVATE KEY-----",
        "-----END RSA PRIVATE KEY-----",
    );
    const PKCS8: (&str, &str) = ("-----BEGIN PRIVATE KEY-----", "-----END PRIVATE KEY-----");
    let pem = pem.trim();
    let (pkcs8, (begin, end)) = if pem.starts_with(PKCS1.0) {
        (false, PKCS1)
    } else {
        (true, PKCS8)
    };
    let body = pem.strip_prefix(begin)?.strip_suffix(end)?;
    let der = STANDARD
        .decode(
            body.chars()
                .filter(|ch| !ch.is_ascii_whitespace())
                .collect::<String>(),
        )
        .ok()?;
    if pkcs8 {
        RsaKeyPair::from_pkcs8(&der).ok()
    } else {
        RsaKeyPair::from_der(&der).ok()
    }
}

/// Applies Orbit's outbound hardening to a GitHub request: no host proxy and no redirects, so an App JWT or
/// installation token only ever reaches the configured API.
pub(crate) fn hardened(request: PendingRequest) -> PendingRequest {
    request.configure_transport(|transport| {
        orbit_http::HardenedClient::new(CONNECT_TIMEOUT, READ_TIMEOUT).apply(transport)
    })
}

/// A request to GitHub's REST/GraphQL API with an explicit `Accept` header.
pub(super) fn request_with_accept(
    method: client::reqwest::Method,
    api: &str,
    path: &str,
    accept: &str,
) -> PendingRequest {
    hardened(client::request(
        method,
        format!("{}{path}", api.trim_end_matches('/')),
    ))
    .header("Accept", accept)
    .header("X-GitHub-Api-Version", "2022-11-28")
    .user_agent("orbit-hub")
    .timeout(15.seconds())
}

/// A request to GitHub's REST API with its version headers.
fn request(method: client::reqwest::Method, api: &str, path: &str) -> PendingRequest {
    request_with_accept(method, api, path, "application/vnd.github+json")
}

/// GitHub's answer with a body of at most [`BODY_LIMIT`] bytes.
pub(crate) struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
    /// Set when the shared client recognized this answer as a primary or secondary rate limit.
    rate_limit: Option<orbit_github_api::RateLimit>,
}

impl Answer {
    pub(crate) fn status(&self) -> StatusCode {
        self.status
    }

    pub(crate) fn successful(&self) -> bool {
        self.status.is_success()
    }

    pub(crate) fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    pub(crate) fn rate_limit(&self) -> Option<orbit_github_api::RateLimit> {
        self.rate_limit
    }

    pub(crate) fn json<T: serde::de::DeserializeOwned>(&self) -> serde_json::Result<T> {
        serde_json::from_slice(&self.body)
    }

    pub(crate) fn body(&self) -> &[u8] {
        &self.body
    }
}

/// Sends a request; any failure to get an answer, or an answer over [`BODY_LIMIT`], is [`GitHubError::Unavailable`].
/// The body is read as it arrives and the read stops once it passes the limit.
async fn send(request: PendingRequest) -> Result<Answer> {
    send_bounded(request, BODY_LIMIT).await
}

/// Why no installation token could be had. Callers that cannot wait for a rate limit read it as a [`GitHubError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenError {
    /// GitHub's rate limit stops the installation lookup or the mint until this time.
    RateLimited(DateTime<Utc>),
    /// GitHub turned the request down or its answer makes no sense: asking again gives the same.
    Refused,
    /// Any other failure.
    Failed(GitHubError),
}

impl From<GitHubError> for TokenError {
    fn from(error: GitHubError) -> Self {
        Self::Failed(error)
    }
}

impl From<TokenError> for GitHubError {
    fn from(error: TokenError) -> Self {
        match error {
            TokenError::RateLimited(_) | TokenError::Refused => Self::Unavailable,
            TokenError::Failed(error) => error,
        }
    }
}

/// [`send`] for the steps to an installation token: a rate limit keeps its retry time, whether GitHub answered with it
/// or the shared client held the request back.
async fn send_for_token(request: PendingRequest) -> std::result::Result<Answer, TokenError> {
    let answer = send_checked(request, BODY_LIMIT)
        .await
        .map_err(|error| match error {
            orbit_github_api::ApiError::RateLimited(limit) => {
                TokenError::RateLimited(limit.retry_at)
            }
            error => {
                tracing::warn!(%error, "GitHub request failed");
                if transient_error(&error) {
                    TokenError::Failed(GitHubError::Unavailable)
                } else {
                    TokenError::Refused
                }
            }
        })?;
    match answer.rate_limit() {
        Some(limit) => Err(TokenError::RateLimited(limit.retry_at)),
        None => Ok(answer),
    }
}

/// Sends a request with an explicit response byte cap (e.g. 8 MiB for raw PR diffs, 1 MiB for file expansion),
/// routed through the shared [`orbit_github_api::GitHubApi`] rate-limit and `ETag` service.
pub(super) async fn send_bounded(request: PendingRequest, limit: usize) -> Result<Answer> {
    send_checked(request, limit).await.map_err(|err| {
        // `GitHubApi::send` already logs rate-limit sheds; only log transport/body failures here.
        if !matches!(err, orbit_github_api::ApiError::RateLimited(_)) {
            tracing::warn!(%err, "GitHub request failed");
        }
        GitHubError::Unavailable
    })
}

/// Sends a request through [`orbit_github_api::GitHubApi`] while returning the raw [`orbit_github_api::ApiError`]
/// so callers (such as `read_cache`-backed reads) can distinguish rate-limit sheds from other failures.
pub(super) async fn send_checked(
    request: PendingRequest,
    limit: usize,
) -> std::result::Result<Answer, orbit_github_api::ApiError> {
    let spec = pending_to_spec(&request, limit)
        .map_err(|_| orbit_github_api::ApiError::InvalidRequest("invalid pending request"))?;
    let response = orbit_github_api::GitHubApi::resolve_current()
        .await
        .send(spec)
        .await?;
    Ok(Answer {
        status: response.status(),
        headers: response.headers().clone(),
        rate_limit: response.rate_limit(),
        body: response.into_body(),
    })
}

fn pending_to_spec(
    request: &PendingRequest,
    limit: usize,
) -> Result<orbit_github_api::RequestSpec> {
    use orbit_github_api::RequestSpec;

    let url = request.url().map_err(|_| GitHubError::Unavailable)?;
    let url_str = url.as_str().to_owned();
    let path = url.path();
    let method = request.method().clone();
    let is_get = method == client::reqwest::Method::GET;
    let body_bytes = request.body_bytes();

    let (caller, priority, cache) = classify_route(path, is_get, body_bytes.as_deref());
    let mut spec = RequestSpec::new(caller, method, url_str)
        .priority(priority)
        .cache(cache)
        .body_limit(limit);

    let mut content_type: Option<String> = None;
    for (name, value) in request.header_map() {
        let Ok(val_str) = value.to_str() else {
            continue;
        };
        let key = name.as_str();
        if key.eq_ignore_ascii_case("authorization") {
            if let Some(token) = val_str
                .strip_prefix("Bearer ")
                .or_else(|| val_str.strip_prefix("bearer "))
            {
                spec = spec.bearer_token(token);
            }
        } else if key.eq_ignore_ascii_case("accept") {
            spec = spec.accept(val_str);
        } else if key.eq_ignore_ascii_case("content-type") {
            content_type = Some(val_str.to_owned());
        } else if !key.eq_ignore_ascii_case("user-agent")
            && !key.eq_ignore_ascii_case("x-github-api-version")
        {
            spec = spec.header(key, val_str);
        }
    }
    if let Some(body) = body_bytes {
        let ct = content_type.unwrap_or_else(|| "application/json".to_owned());
        spec = spec.raw_body(body.to_vec(), ct);
    }
    Ok(spec)
}

fn is_graphql_mutation(body: Option<&[u8]>) -> bool {
    let Some(bytes) = body else {
        return false;
    };
    let Ok(val) = serde_json::from_slice::<Value>(bytes) else {
        return false;
    };
    val.get("query")
        .and_then(Value::as_str)
        .is_some_and(|q| q.trim_start().starts_with("mutation"))
}

fn classify_route(
    path: &str,
    is_get: bool,
    body: Option<&[u8]>,
) -> (
    &'static str,
    orbit_github_api::Priority,
    orbit_github_api::CachePolicy,
) {
    use orbit_github_api::{CachePolicy, Priority};

    if path.contains("/access_tokens") || path.ends_with("/installation") || path == "/app" {
        return ("github.token_mint", Priority::Critical, CachePolicy::Bypass);
    }
    if path.contains("/app/hook/deliveries") {
        return (
            "github.webhooks",
            if is_get {
                Priority::Background
            } else {
                Priority::Interactive
            },
            CachePolicy::Bypass,
        );
    }
    if path.contains("/actions/runs") || path.contains("/actions/jobs") {
        return (
            "actions_observer",
            Priority::Background,
            if is_get {
                CachePolicy::Conditional
            } else {
                CachePolicy::Bypass
            },
        );
    }
    if path.contains("/actions/runners") {
        return (
            "ci_inventory",
            if is_get {
                Priority::Interactive
            } else {
                Priority::Critical
            },
            if is_get {
                CachePolicy::Conditional
            } else {
                CachePolicy::Bypass
            },
        );
    }
    if path.ends_with("/graphql") {
        let priority = if is_graphql_mutation(body) {
            Priority::Critical
        } else {
            Priority::Interactive
        };
        return ("pull_requests.graphql", priority, CachePolicy::Bypass);
    }
    if path.contains("/pulls") {
        return (
            "pull_requests",
            if is_get {
                Priority::Interactive
            } else {
                Priority::Critical
            },
            if is_get {
                CachePolicy::Conditional
            } else {
                CachePolicy::Bypass
            },
        );
    }
    if path.contains("/releases") {
        return (
            "release",
            if is_get {
                Priority::Background
            } else {
                Priority::Critical
            },
            if is_get {
                CachePolicy::Conditional
            } else {
                CachePolicy::Bypass
            },
        );
    }
    if path.contains("/check-runs") || path.contains("/check-suites") {
        return (
            "deploy_checks",
            Priority::Background,
            if is_get {
                CachePolicy::Conditional
            } else {
                CachePolicy::Bypass
            },
        );
    }
    if is_get {
        (
            "github.rest",
            Priority::Interactive,
            CachePolicy::Conditional,
        )
    } else {
        ("github.rest", Priority::Critical, CachePolicy::Bypass)
    }
}

/// Whether GitHub, or its file storage, may answer differently next time: it was too slow, too busy or broken, or it
/// limits the rate, which it also says with 403.
fn transient_status(status: StatusCode, rate_limited: bool) -> bool {
    rate_limited
        || status.is_server_error()
        || matches!(
            status,
            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
        )
}

/// Whether a request that got no answer may get one next time.
fn transient_error(error: &orbit_github_api::ApiError) -> bool {
    use orbit_github_api::ApiError;
    matches!(error, ApiError::Transport { .. } | ApiError::RateLimited(_))
}

/// [`ok_json`] for the steps to an installation token.
fn token_json(response: &Answer) -> std::result::Result<Value, TokenError> {
    if transient_status(response.status(), response.rate_limit().is_some()) {
        return Err(GitHubError::Unavailable.into());
    }
    ok_json(response).map_err(|_| TokenError::Refused)
}

/// The JSON of a 2xx answer.
fn ok_json(response: &Answer) -> Result<Value> {
    if !response.successful() {
        return Err(GitHubError::Unavailable);
    }
    response.json().map_err(|_| GitHubError::Unavailable)
}

/// What a manifest conversion gave: the App, its key and its webhook secret, once.
pub struct Registered {
    pub identity: Identity,
    pub private_key: String,
    pub webhook_secret: Option<String>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub events: Option<Vec<String>>,
}

impl std::fmt::Debug for Registered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registered")
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

/// A one-time manifest code as GitHub sends it: short, letters, digits, `-` and `_`.
pub fn valid_code(code: &str) -> bool {
    (1..=4096).contains(&code.len())
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Exchanges a manifest's one-time `code` for the App GitHub just created (`POST /app-manifests/{code}/conversions`).
pub async fn convert_manifest(api: &str, code: &str) -> Result<Registered> {
    if !valid_code(code) {
        return Err(GitHubError::Invalid("code"));
    }
    let response = send(request(
        client::reqwest::Method::POST,
        api,
        &format!("/app-manifests/{code}/conversions"),
    ))
    .await?;
    let data = ok_json(&response)?;
    let identity = identity(&data)?;
    let pem = data["pem"]
        .as_str()
        .filter(|pem| (64..=32768).contains(&pem.len()) && rsa_key(pem).is_some())
        .ok_or(GitHubError::Unavailable)?;
    let webhook_secret = data["webhook_secret"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let client_id = data["client_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let client_secret = data["client_secret"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok(Registered {
        identity,
        private_key: pem.to_owned(),
        webhook_secret,
        client_id,
        client_secret,
        events: app_events(&data)?,
    })
}

/// The App's identity from a conversion or `GET /app` answer.
fn identity(data: &Value) -> Result<Identity> {
    let text = |value: &Value, most: usize| {
        value
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= most)
            .map(str::to_owned)
    };
    let app_id = data["id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or(GitHubError::Unavailable)?;
    let slug = text(&data["slug"], 100)
        .filter(|s| {
            s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
        .ok_or(GitHubError::Unavailable)?;
    let name = text(&data["name"], 255).ok_or(GitHubError::Unavailable)?;
    let owner = text(&data["owner"]["login"], 100).ok_or(GitHubError::Unavailable)?;
    let owner_type = account_type(&data["owner"]["type"])?;
    let url = text(&data["html_url"], 2048)
        .filter(|u| u.starts_with("https://github.com/apps/"))
        .ok_or(GitHubError::Unavailable)?;
    Ok(Identity {
        app_id,
        slug,
        name,
        owner,
        owner_type,
        url,
    })
}

fn account_type(value: &Value) -> Result<OwnerType> {
    match value.as_str() {
        Some("User") => Ok(OwnerType::User),
        Some("Organization") => Ok(OwnerType::Organization),
        _ => Err(GitHubError::Unavailable),
    }
}

/// The App's verified identity and its reported webhook subscriptions.
#[derive(Debug)]
pub struct AppIdentity {
    pub identity: Identity,
    pub events: Option<Vec<String>>,
}

fn app_events(data: &Value) -> Result<Option<Vec<String>>> {
    serde_json::from_value(data["events"].clone()).map_err(|_| GitHubError::Unavailable)
}

/// Reads the App signed for by `credentials` using GitHub's `GET /app`.
pub async fn app_identity(api: &str, credentials: &Credentials) -> Result<AppIdentity> {
    let jwt = credentials.jwt().await?;
    let response = send(request(client::reqwest::Method::GET, api, "/app").token(&jwt)).await?;
    let data = ok_json(&response)?;
    let identity = identity(&data)?;
    if identity.app_id != credentials.app_id {
        return Err(GitHubError::Unavailable);
    }
    Ok(AppIdentity {
        identity,
        events: app_events(&data)?,
    })
}

/// Every installation of the App (`GET /app/installations`), up to [`PAGES`] pages. A row of another App, a repeated
/// installation or a malformed row fails the whole read, so a partial list is never stored.
pub async fn installations(api: &str, credentials: &Credentials) -> Result<Vec<Installation>> {
    let jwt = credentials.jwt().await?;
    let mut rows_seen = std::collections::HashSet::new();
    let mut installations = Vec::new();
    for page in 1..=PAGES {
        let response = send(
            request(client::reqwest::Method::GET, api, "/app/installations")
                .token(&jwt)
                .query([("per_page", PAGE_SIZE), ("page", page)]),
        )
        .await?;
        let data = ok_json(&response)?;
        let rows = data
            .as_array()
            .filter(|rows| rows.len() <= PAGE_SIZE)
            .ok_or(GitHubError::Unavailable)?;
        for row in rows {
            let installation = installation(row, credentials.app_id)?;
            if !rows_seen.insert(installation.id) {
                return Err(GitHubError::Unavailable);
            }
            installations.push(installation);
        }
        if rows.len() < PAGE_SIZE {
            return Ok(installations);
        }
    }
    Err(GitHubError::Unavailable)
}

/// Whether GitHub says now that `repository` is public. It is asked for the repositories that the App has on the account of the
/// owner, always for all of them, so no request names the one that is meant. One that is not among them is not known to be public.
pub async fn is_public(
    api: &str,
    credentials: &Credentials,
    repository: &Repository,
) -> Result<bool> {
    let owner = |installation: &&Installation| {
        !installation.suspended && installation.account.eq_ignore_ascii_case(&repository.owner)
    };
    let installations = installations(api, credentials).await?;
    let Some(installation) = installations.iter().find(owner) else {
        return Ok(false);
    };
    let wanted = BTreeMap::from([("metadata".to_owned(), "read".to_owned())]);
    let path = format!("/app/installations/{}/access_tokens", installation.id);
    let response = send(
        request(client::reqwest::Method::POST, api, &path)
            .token(&credentials.jwt().await?)
            .json(json!({"permissions": wanted})),
    )
    .await?;
    let (token, _) = token::checked(&token_json(&response)?, &wanted, Utc::now())
        .ok_or(GitHubError::Unavailable)?;
    let name = format!("{}/{}", repository.owner, repository.name);
    let mut public = false;
    for page in 1..=PAGES {
        let response = send(
            request(
                client::reqwest::Method::GET,
                api,
                "/installation/repositories",
            )
            .token(&token)
            .query([("per_page", PAGE_SIZE), ("page", page)]),
        )
        .await?;
        let data = ok_json(&response)?;
        let rows = data["repositories"]
            .as_array()
            .ok_or(GitHubError::Unavailable)?;
        public |= rows.iter().any(|row| {
            let named = row["full_name"].as_str();
            named.is_some_and(|named| named.eq_ignore_ascii_case(&name))
                && row["private"] == false
                // An internal repository is not private either.
                && row["visibility"].as_str().is_none_or(|of| of == "public")
        });
        if rows.len() < PAGE_SIZE {
            break;
        }
    }
    Ok(public)
}

fn installation(row: &Value, app_id: i64) -> Result<Installation> {
    let id = row["id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or(GitHubError::Unavailable)?;
    if row["app_id"].as_i64() != Some(app_id) {
        return Err(GitHubError::Unavailable);
    }
    let account = row["account"]["login"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 100)
        .ok_or(GitHubError::Unavailable)?
        .to_owned();
    let account_type = account_type(&row["account"]["type"])?;
    let repositories = match row["repository_selection"].as_str() {
        Some("all") => RepositorySelection::All,
        Some("selected") => RepositorySelection::Selected,
        _ => return Err(GitHubError::Unavailable),
    };
    let suspended = match row.get("suspended_at") {
        Some(Value::Null) => false,
        Some(Value::String(_)) => true,
        _ => return Err(GitHubError::Unavailable),
    };
    Ok(Installation {
        id,
        account,
        account_type,
        repositories,
        suspended,
    })
}

/// Whether `header` (`X-Hub-Signature-256: sha256=<hex>`) is the HMAC-SHA256 of `body` under the webhook `secret`.
/// The comparison takes the same time whatever the header holds.
pub fn signature_valid(secret: &[u8], body: &[u8], header: Option<&str>) -> bool {
    let Some(given) = header
        .and_then(|h| h.strip_prefix("sha256="))
        .and_then(|hex| {
            data_encoding::HEXLOWER_PERMISSIVE
                .decode(hex.as_bytes())
                .ok()
        })
    else {
        return false;
    };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&given).is_ok()
}
