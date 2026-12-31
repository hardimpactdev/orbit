//! Centralized, rate-limit-aware GitHub API client surface.
//!
//! Every outbound GitHub REST and GraphQL request routes through [`GitHubApi`], which:
//! - enforces hardened outbound transport ([`orbit_http::HardenedClient`]: no proxy, no redirects,
//!   explicit connect/read timeouts, bounded body reads);
//! - tracks live `x-ratelimit-*` and `retry-after` headers per `(Scope, Bucket)` across all callers;
//! - reserves remaining quota for high-priority work by shedding [`Priority::Background`] and
//!   [`Priority::Interactive`] calls before the installation hits `0`;
//! - supports bounded conditional `ETag` (`If-None-Match` -> `304 Not Modified`, 0 quota cost);
//! - records rolling 60-minute per-caller accounting exposed through [`GitHubApi::snapshot`].

mod etag;
mod ledger;

#[cfg(test)]
mod tests;

use std::fmt;
#[cfg(feature = "laravel-client")]
use std::sync::OnceLock;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::{
    Method, StatusCode, Url,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use serde::{Serialize, de::DeserializeOwned};
use zeroize::Zeroizing;

use etag::{CacheKey, CachedEntry, EtagCache};
pub use ledger::{CallerStats, QuotaEntry};
use ledger::{Ledger, ResponseObservation, ResponseOrigin, fingerprint};

/// Default response body cap (2 MiB) when a caller does not specify one.
pub const DEFAULT_BODY_LIMIT: usize = 2 * 1024 * 1024;

/// Default TCP connect timeout for GitHub API calls.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Default read/request timeout for GitHub API calls.
pub const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(15);

/// Default GitHub REST API `Accept` media type.
pub const DEFAULT_ACCEPT: &str = "application/vnd.github+json";

/// Default `X-GitHub-Api-Version` header value.
pub const GITHUB_API_VERSION: &str = "2022-11-28";

/// Default `User-Agent` header value.
pub const DEFAULT_USER_AGENT: &str = "orbit-hub";

/// Injectable clock for deterministic testing.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// Caller priority tier governing quota admission when remaining budget runs low.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Priority {
    /// Background polling, observers, periodic ticks, and webhook hints.
    /// Shed once remaining quota falls below [`BudgetPolicy::background_floor`].
    Background,
    /// Interactive or on-demand API/UI reads.
    /// Shed once remaining quota falls below [`BudgetPolicy::interactive_floor`].
    Interactive,
    /// Task publishes, merge queue operations, blocker ancestry checks, PR mutations, and auth.
    /// Admitted while any primary quota remains (`remaining > 0`).
    Critical,
}

/// Whether a `GET` request participates in conditional `ETag` (`If-None-Match`) caching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CachePolicy {
    /// Do not read or store `ETag` entries.
    Bypass,
    /// Send `If-None-Match` when cached and serve `304 Not Modified` from the cached body.
    Conditional,
}

/// GitHub rate-limit resource bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Bucket {
    /// Primary REST API (`/repos`, `/repositories`, `/orgs`, `/app`, ...).
    Core,
    /// GraphQL API (`/graphql`).
    GraphQl,
    /// Search API (`/search/*`).
    Search,
    /// Any other named GitHub rate-limit resource.
    Other,
}

impl Bucket {
    pub(crate) fn from_resource(value: &str) -> Self {
        match value.to_ascii_lowercase().as_str() {
            "core" => Self::Core,
            "graphql" => Self::GraphQl,
            "search" => Self::Search,
            _ => Self::Other,
        }
    }

    pub(crate) fn infer_from_url(url: &str) -> Self {
        if let Ok(parsed) = Url::parse(url) {
            let path = parsed.path();
            if path.ends_with("/graphql") {
                return Self::GraphQl;
            }
            if path.contains("/search/") {
                return Self::Search;
            }
        }
        Self::Core
    }
}

/// Quota tracking scope identifying which GitHub rate-limit pool a request draws from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Scope {
    /// A GitHub App's own requests, shared across rotations of its JWT.
    App(i64),
    /// A GitHub App installation ID (shared across all tokens minted for that installation).
    Installation(i64),
    /// Non-reversible 64-bit fingerprint of a bearer token whose installation ID was not bound.
    Token(u64),
    /// Unauthenticated requests against a normalized API host.
    Unauthenticated(String),
}

impl Scope {
    pub(crate) fn label(&self) -> String {
        match self {
            Self::App(id) => format!("app:{id}"),
            Self::Installation(id) => format!("installation:{id}"),
            Self::Token(hash) => format!("token:{hash:016x}"),
            Self::Unauthenticated(host) => format!("unauthenticated:{host}"),
        }
    }
}

/// Kind of GitHub rate limit encountered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RateLimitKind {
    /// Hourly primary quota exhausted or reserved by priority policy.
    Primary,
    /// Secondary (abuse/concurrency) limit with `retry-after` or backoff.
    Secondary,
}

/// Details of a pre-flight shed or upstream GitHub rate limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RateLimit {
    /// Primary vs secondary limit.
    pub kind: RateLimitKind,
    /// Earliest time the caller should retry.
    pub retry_at: DateTime<Utc>,
    /// Whether GitHub explicitly stated the retry time (`x-ratelimit-reset` / `retry-after`).
    pub stated: bool,
    /// `true` when [`GitHubApi`] shed a low-priority request before hitting GitHub to preserve quota.
    pub priority_shed: bool,
}

/// Quota reservation thresholds enforced before sending non-critical requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetPolicy {
    /// Minimum remaining primary quota required to admit [`Priority::Background`] requests.
    pub background_floor: u32,
    /// Minimum remaining primary quota required to admit [`Priority::Interactive`] requests.
    pub interactive_floor: u32,
}

impl Default for BudgetPolicy {
    fn default() -> Self {
        Self {
            background_floor: 1_000,
            interactive_floor: 250,
        }
    }
}

/// Error returned when [`GitHubApi`] cannot complete or admit a request.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ApiError {
    /// Request URL, header, or body could not be constructed.
    InvalidRequest(&'static str),
    /// Request was shed pre-flight due to priority reservation or active rate-limit backoff.
    RateLimited(RateLimit),
    /// Underlying HTTP transport failure or timeout.
    Transport {
        /// Whether the underlying failure was a timeout.
        timeout: bool,
    },
    /// Response body exceeded the configured byte cap.
    BodyTooLarge {
        /// Configured byte cap.
        limit: usize,
    },
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest(reason) => write!(f, "invalid GitHub API request: {reason}"),
            Self::RateLimited(limit) if limit.priority_shed => write!(
                f,
                "GitHub API request shed to preserve quota until {}",
                limit.retry_at.to_rfc3339()
            ),
            Self::RateLimited(limit) => write!(
                f,
                "GitHub API rate limit active until {}",
                limit.retry_at.to_rfc3339()
            ),
            Self::Transport { timeout: true } => f.write_str("GitHub API request timed out"),
            Self::Transport { timeout: false } => f.write_str("GitHub API transport error"),
            Self::BodyTooLarge { limit } => {
                write!(f, "GitHub API response exceeded {limit} byte limit")
            }
        }
    }
}

impl std::error::Error for ApiError {}

/// Whether a response body exceeding `body_limit` fails the call or stops reading at the limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BodyLimitMode {
    /// Return [`ApiError::BodyTooLarge`] if the response exceeds `body_limit`.
    Reject,
    /// Stop reading once `body_limit` bytes have been buffered and return the prefix.
    Truncate,
}

/// Outbound GitHub API request specification.
#[derive(Clone)]
pub struct RequestSpec {
    /// Static label identifying the calling subsystem for quota accounting.
    pub caller: &'static str,
    /// HTTP method.
    pub method: Method,
    /// Full request URL (including any query string).
    pub url: String,
    /// Optional query parameters appended to `url`.
    pub query: Vec<(String, String)>,
    /// Bearer token (installation token, App JWT, or OAuth token), if any.
    pub bearer_token: Option<Zeroizing<String>>,
    /// Explicit GitHub App installation ID when known by the caller.
    pub installation_id: Option<i64>,
    /// Explicit GitHub App ID when authenticating with a trusted App JWT.
    pub app_id: Option<i64>,
    /// Optional explicit rate-limit bucket override (inferred from URL when `None`).
    pub bucket: Option<Bucket>,
    /// Caller priority tier for budget reservation.
    pub priority: Priority,
    /// Conditional `ETag` caching policy (`GET` only).
    pub cache: CachePolicy,
    /// `Accept` header value.
    pub accept: String,
    /// Additional request headers.
    pub headers: Vec<(String, String)>,
    /// Optional request body bytes.
    pub body: Option<Vec<u8>>,
    /// Optional `Content-Type` header when `body` is present.
    pub content_type: Option<String>,
    /// Maximum allowed response body size in bytes.
    pub body_limit: usize,
    /// How responses larger than `body_limit` are handled.
    pub body_limit_mode: BodyLimitMode,
    /// Per-request timeout.
    pub timeout: Duration,
    /// How long the server may send nothing, before or within its answer. `timeout` when `None`.
    pub idle_timeout: Option<Duration>,
    /// Maximum HTTPS redirects to follow (`0` = no redirects, the hardened default).
    pub max_https_redirects: usize,
}

impl fmt::Debug for RequestSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestSpec")
            .field("caller", &self.caller)
            .field("method", &self.method)
            .field("url", &self.url)
            .field("installation_id", &self.installation_id)
            .field("app_id", &self.app_id)
            .field("priority", &self.priority)
            .field("cache", &self.cache)
            .field("has_token", &self.bearer_token.is_some())
            .finish_non_exhaustive()
    }
}

impl RequestSpec {
    /// Creates a new request specification with hardened defaults (`Priority::Interactive`,
    /// `CachePolicy::Bypass`, 2 MiB body cap, 15s timeout, no redirects).
    pub fn new(caller: &'static str, method: Method, url: impl Into<String>) -> Self {
        Self {
            caller,
            method,
            url: url.into(),
            query: Vec::new(),
            bearer_token: None,
            installation_id: None,
            app_id: None,
            bucket: None,
            priority: Priority::Interactive,
            cache: CachePolicy::Bypass,
            accept: DEFAULT_ACCEPT.to_owned(),
            headers: Vec::new(),
            body: None,
            content_type: None,
            body_limit: DEFAULT_BODY_LIMIT,
            body_limit_mode: BodyLimitMode::Reject,
            timeout: DEFAULT_READ_TIMEOUT,
            idle_timeout: None,
            max_https_redirects: 0,
        }
    }

    /// Creates a request targeting `api` + `path` (handling trailing slashes cleanly).
    pub fn path(caller: &'static str, method: Method, api: &str, path: &str) -> Self {
        Self::new(
            caller,
            method,
            format!("{}{path}", api.trim_end_matches('/')),
        )
    }

    /// Sets the bearer authorization token.
    #[must_use]
    pub fn bearer_token(mut self, token: impl Into<String>) -> Self {
        self.bearer_token = Some(Zeroizing::new(token.into()));
        self
    }

    /// Associates the request with an explicit GitHub App installation ID.
    #[must_use]
    pub fn installation_id(mut self, id: i64) -> Self {
        self.installation_id = Some(id);
        self
    }

    /// Associates the request with an explicit GitHub App ID.
    #[must_use]
    pub fn app_id(mut self, id: i64) -> Self {
        self.app_id = Some(id);
        self
    }

    /// Sets the caller priority tier.
    #[must_use]
    pub fn priority(mut self, priority: Priority) -> Self {
        self.priority = priority;
        self
    }

    /// Sets the conditional `ETag` cache policy.
    #[must_use]
    pub fn cache(mut self, cache: CachePolicy) -> Self {
        self.cache = cache;
        self
    }

    /// Overrides the `Accept` header.
    #[must_use]
    pub fn accept(mut self, accept: impl Into<String>) -> Self {
        self.accept = accept.into();
        self
    }

    /// Appends query key-value pairs.
    #[must_use]
    pub fn query(mut self, pairs: impl IntoIterator<Item = (String, String)>) -> Self {
        self.query.extend(pairs);
        self
    }

    /// Appends a custom header.
    #[must_use]
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Sets a JSON request body.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError::InvalidRequest`] if `value` cannot be serialized to JSON.
    pub fn json_body(mut self, value: &impl Serialize) -> Result<Self, ApiError> {
        let bytes = serde_json::to_vec(value)
            .map_err(|_| ApiError::InvalidRequest("failed to serialize JSON body"))?;
        self.body = Some(bytes);
        self.content_type = Some("application/json".to_owned());
        Ok(self)
    }

    /// Sets a raw request body and content type.
    #[must_use]
    pub fn raw_body(mut self, bytes: Vec<u8>, content_type: impl Into<String>) -> Self {
        self.body = Some(bytes);
        self.content_type = Some(content_type.into());
        self
    }

    /// Overrides the maximum response body size in bytes.
    #[must_use]
    pub fn body_limit(mut self, limit: usize) -> Self {
        self.body_limit = limit;
        self
    }

    /// Stops reading cleanly once `body_limit` bytes have been buffered instead of failing with
    /// [`ApiError::BodyTooLarge`] (used for bounded log tails).
    #[must_use]
    pub fn truncate_at_limit(mut self) -> Self {
        self.body_limit_mode = BodyLimitMode::Truncate;
        self
    }

    /// Overrides the per-request timeout.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Gives up once the server sends nothing for `idle`, however much of the whole request's `timeout` is left. For a
    /// large download, whose total time says nothing about a dead connection.
    #[must_use]
    pub fn idle_timeout(mut self, idle: Duration) -> Self {
        self.idle_timeout = Some(idle);
        self
    }

    /// Allows up to `hops` HTTPS redirects (e.g. for GitHub Actions job log downloads).
    #[must_use]
    pub fn follow_https_redirects(mut self, hops: usize) -> Self {
        self.max_https_redirects = hops;
        self
    }

    fn full_url(&self) -> Result<Url, ApiError> {
        let mut parsed =
            Url::parse(&self.url).map_err(|_| ApiError::InvalidRequest("malformed URL"))?;
        if !self.query.is_empty() {
            let mut pairs = parsed.query_pairs_mut();
            for (k, v) in &self.query {
                pairs.append_pair(k, v);
            }
        }
        Ok(parsed)
    }
}

/// Completed GitHub API response.
#[derive(Debug, Clone)]
pub struct Response {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
    from_cache: bool,
    rate_limit: Option<RateLimit>,
}

impl Response {
    /// HTTP status code (`200 OK` when served from a `304 Not Modified` `ETag` cache hit).
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// Whether the HTTP status is 2xx.
    pub fn successful(&self) -> bool {
        self.status.is_success()
    }

    /// Response headers from GitHub.
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// Response body bytes.
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// Consumes the response and returns the raw body bytes.
    pub fn into_body(self) -> Vec<u8> {
        self.body
    }

    /// Whether this response was satisfied from the conditional `ETag` cache (`304 Not Modified`).
    pub fn from_cache(&self) -> bool {
        self.from_cache
    }

    /// Rate-limit refusal detected on this response, if GitHub answered `403`/`429` with rate-limit headers.
    pub fn rate_limit(&self) -> Option<RateLimit> {
        self.rate_limit
    }

    /// Deserializes the response body as JSON.
    ///
    /// # Errors
    ///
    /// Returns a `serde_json::Error` if the body is not valid JSON for `T`.
    pub fn json<T: DeserializeOwned>(&self) -> serde_json::Result<T> {
        serde_json::from_slice(&self.body)
    }
}

/// Live snapshot of shared GitHub API quotas and per-caller 60-minute usage.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Snapshot {
    /// Timestamp when the snapshot was captured.
    pub observed_at: DateTime<Utc>,
    /// Live quota ledger entries per `(scope, bucket)`.
    pub quotas: Vec<QuotaEntry>,
    /// Per-caller usage over the last 60 minutes, sorted by highest request volume.
    pub callers: Vec<CallerStats>,
}

#[derive(Clone)]
enum Transport {
    #[cfg(feature = "laravel-client")]
    Laravel,
    Standalone {
        no_redirect: reqwest::Client,
        redirect_3: reqwest::Client,
    },
}

impl fmt::Debug for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(feature = "laravel-client")]
            Self::Laravel => f.write_str("Transport::Laravel"),
            Self::Standalone { .. } => f.write_str("Transport::Standalone"),
        }
    }
}

struct Inner {
    transport: Transport,
    policy: BudgetPolicy,
    clock: Mutex<Clock>,
    ledger: Mutex<Ledger>,
    etag: Mutex<EtagCache>,
}

/// Centralized, rate-limit-aware GitHub API service.
///
/// Cheap to clone (`Arc`-backed): all clones share the same quota ledger, token->installation
/// binding table, conditional `ETag` cache, and per-caller counters.
#[derive(Clone)]
pub struct GitHubApi(Arc<Inner>);

impl fmt::Debug for GitHubApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitHubApi")
            .field("transport", &self.0.transport)
            .field("policy", &self.0.policy)
            .finish_non_exhaustive()
    }
}

impl Default for GitHubApi {
    fn default() -> Self {
        #[cfg(feature = "laravel-client")]
        {
            Self::laravel()
        }
        #[cfg(not(feature = "laravel-client"))]
        {
            Self::standalone()
        }
    }
}

impl GitHubApi {
    /// Creates a service backed by `laravel::http::client` so `laravel::http::client::fake()`
    /// works seamlessly in tests while enforcing `orbit_http::HardenedClient` in production.
    #[cfg(feature = "laravel-client")]
    pub fn laravel() -> Self {
        Self::build(
            Transport::Laravel,
            BudgetPolicy::default(),
            Arc::new(Utc::now),
        )
    }

    /// Creates a standalone service backed directly by [`orbit_http::hardened_client`] (no Laravel
    /// application container required).
    ///
    /// # Panics
    ///
    /// Panics if the TLS backend cannot construct a `reqwest::Client`.
    pub fn standalone() -> Self {
        let no_redirect =
            orbit_http::hardened_client(DEFAULT_CONNECT_TIMEOUT, DEFAULT_READ_TIMEOUT)
                .user_agent(DEFAULT_USER_AGENT)
                .build()
                .expect("hardened GitHub API client builds");
        let redirect_3 =
            orbit_http::HardenedClient::new(DEFAULT_CONNECT_TIMEOUT, DEFAULT_READ_TIMEOUT)
                .follow_https_redirects(3)
                .builder()
                .user_agent(DEFAULT_USER_AGENT)
                .build()
                .expect("hardened redirect GitHub API client builds");
        Self::build(
            Transport::Standalone {
                no_redirect,
                redirect_3,
            },
            BudgetPolicy::default(),
            Arc::new(Utc::now),
        )
    }

    fn build(transport: Transport, policy: BudgetPolicy, clock: Clock) -> Self {
        Self(Arc::new(Inner {
            transport,
            policy,
            clock: Mutex::new(clock),
            ledger: Mutex::new(Ledger::default()),
            etag: Mutex::new(EtagCache::default()),
        }))
    }

    fn now(&self) -> DateTime<Utc> {
        let clock = Arc::clone(&self.0.clock.lock().unwrap_or_else(PoisonError::into_inner));
        clock()
    }

    /// Returns a new [`GitHubApi`] with a custom [`BudgetPolicy`] and fresh ledger.
    #[must_use]
    pub fn with_policy(self, policy: BudgetPolicy) -> Self {
        let clock = Arc::clone(&self.0.clock.lock().unwrap_or_else(PoisonError::into_inner));
        Self::build(self.0.transport.clone(), policy, clock)
    }

    /// Returns a new [`GitHubApi`] using an injectable [`Clock`] and fresh ledger.
    #[must_use]
    pub fn with_clock(self, clock: Clock) -> Self {
        Self::build(self.0.transport.clone(), self.0.policy, clock)
    }

    /// Replaces the clock on this shared service instance (useful for deterministic time-travel tests).
    pub fn set_clock(&self, clock: Clock) {
        *self.0.clock.lock().unwrap_or_else(PoisonError::into_inner) = clock;
    }

    /// Clears tracked rate-limit state and conditional `ETag` entries (e.g. after GitHub App
    /// reconfiguration or between test cases).
    pub fn clear_quotas(&self) {
        self.0
            .ledger
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear_quotas();
        self.0
            .etag
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Resolves the active `laravel::Application` singleton [`GitHubApi`], falling back to a
    /// process-wide default instance when called outside an application context.
    #[cfg(feature = "laravel-client")]
    pub async fn resolve_current() -> Self {
        static FALLBACK: OnceLock<GitHubApi> = OnceLock::new();
        if let Ok(api) = laravel::container::resolve::<Self>().await {
            return (*api).clone();
        }
        FALLBACK.get_or_init(Self::laravel).clone()
    }

    /// Associates a minted installation token (by non-reversible SHA-256 fingerprint) with its
    /// GitHub App installation ID so every downstream caller using that token shares the
    /// installation's quota ledger automatically.
    pub fn bind_token_installation(&self, token: &str, installation_id: i64) {
        self.0
            .ledger
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bind_token_installation(token, installation_id);
    }

    /// Associates a trusted, locally signed GitHub App JWT (by non-reversible SHA-256 fingerprint)
    /// with its GitHub App ID so rotated App JWTs share the App's quota ledger and secondary
    /// backoff without trusting unverified JWT claims.
    pub fn bind_token_app(&self, token: &str, app_id: i64) {
        self.0
            .ledger
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bind_token_app(token, app_id);
    }

    /// Captures a live snapshot of tracked quotas and rolling 60-minute per-caller counters.
    pub fn snapshot(&self) -> Snapshot {
        let now = self.now();
        let (quotas, callers) = self
            .0
            .ledger
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .snapshot(now);
        Snapshot {
            observed_at: now,
            quotas,
            callers,
        }
    }

    /// Executes a GitHub API request through the centralized rate-limit gate, conditional `ETag`
    /// cache, hardened transport, and quota ledger.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError::RateLimited`] if shed pre-flight by priority or active backoff,
    /// [`ApiError::InvalidRequest`] if the URL/headers are malformed, [`ApiError::Transport`] on
    /// network/timeout errors, or [`ApiError::BodyTooLarge`] when the body exceeds `body_limit`.
    pub async fn send(&self, spec: RequestSpec) -> Result<Response, ApiError> {
        Box::pin(self.send_inner(spec)).await
    }

    async fn send_inner(&self, mut spec: RequestSpec) -> Result<Response, ApiError> {
        let now = self.now();
        let url = spec.full_url()?;
        let url_str = url.as_str().to_owned();
        let host = url.host_str().unwrap_or("api.github.com").to_owned();
        let inferred_bucket = spec
            .bucket
            .unwrap_or_else(|| Bucket::infer_from_url(&url_str));

        let token_str = spec.bearer_token.as_deref().map(String::as_str);
        let scope = {
            let mut ledger = self.0.ledger.lock().unwrap_or_else(PoisonError::into_inner);
            let scope = ledger.resolve_scope(spec.installation_id, spec.app_id, token_str, &host);
            if let Err(limit) = ledger.check_and_reserve(
                &scope,
                inferred_bucket,
                spec.priority,
                self.0.policy,
                spec.caller,
                now,
            ) {
                tracing::warn!(
                    caller = spec.caller,
                    scope = %scope.label(),
                    bucket = ?inferred_bucket,
                    priority = ?spec.priority,
                    priority_shed = limit.priority_shed,
                    retry_at = %limit.retry_at,
                    "GitHub API request shed by central quota guard"
                );
                return Err(ApiError::RateLimited(limit));
            }
            scope
        };
        // Ensures the atomic in-flight reservation is always released on completion or cancellation.
        let _in_flight_guard = InFlightGuard {
            inner: Arc::clone(&self.0),
            scope: scope.clone(),
            bucket: inferred_bucket,
        };

        // Never cache truncated responses or short-lived App JWT reads; separate cache keys by
        // credential fingerprint rather than shared installation quota scope.
        let eligible_for_cache = spec.method == Method::GET
            && spec.cache == CachePolicy::Conditional
            && spec.body_limit_mode == BodyLimitMode::Reject
            && !looks_like_jwt(token_str)
            && !matches!(scope, Scope::App(_));
        let cache_key = eligible_for_cache.then(|| CacheKey {
            auth_key: cache_auth_key(token_str, &host),
            url: url_str.clone(),
            accept: spec.accept.clone(),
        });
        let cached_entry = cache_key.as_ref().and_then(|key| {
            self.0
                .etag
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(key)
        });
        let if_none_match = cached_entry.as_ref().map(|entry| entry.etag.as_str());

        let raw = match self.execute(&mut spec, &url, if_none_match).await {
            Ok(raw) => raw,
            Err(ExecError::HeadersReceived {
                status,
                headers,
                from_github_host,
                error,
            }) => {
                let mut ledger = self.0.ledger.lock().unwrap_or_else(PoisonError::into_inner);
                let _ = ledger.record_response(&ResponseObservation {
                    scope: &scope,
                    inferred_bucket,
                    caller: spec.caller,
                    status,
                    headers: &headers,
                    body: &[],
                    origin: ResponseOrigin::Wire,
                    from_github_host,
                    now: self.now(),
                });
                ledger.record_error(spec.caller, self.now());
                return Err(error);
            }
            Err(ExecError::Transport(error)) => {
                self.0
                    .ledger
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .record_error(spec.caller, self.now());
                return Err(error);
            }
        };

        let response_now = self.now();
        if raw.status == StatusCode::NOT_MODIFIED
            && let Some(cached) = cached_entry
        {
            if cached.body.len() > spec.body_limit {
                return Err(ApiError::BodyTooLarge {
                    limit: spec.body_limit,
                });
            }
            let rate_limit = self
                .0
                .ledger
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .record_response(&ResponseObservation {
                    scope: &scope,
                    inferred_bucket,
                    caller: spec.caller,
                    status: StatusCode::NOT_MODIFIED,
                    headers: &raw.headers,
                    body: &[],
                    origin: ResponseOrigin::Cached304,
                    from_github_host: raw.from_github_host,
                    now: response_now,
                });
            let mut merged_headers = cached.headers;
            for (name, value) in &raw.headers {
                merged_headers.insert(name.clone(), value.clone());
            }
            return Ok(Response {
                status: StatusCode::OK,
                headers: merged_headers,
                body: cached.body.to_vec(),
                from_cache: true,
                rate_limit,
            });
        }

        if raw.status == StatusCode::OK
            && let Some(key) = cache_key
            && let Some(etag) = raw
                .headers
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            self.0
                .etag
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(
                    key,
                    CachedEntry {
                        etag: etag.to_owned(),
                        body: Arc::<[u8]>::from(raw.body.as_slice()),
                        headers: raw.headers.clone(),
                    },
                );
        }

        let rate_limit = self
            .0
            .ledger
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record_response(&ResponseObservation {
                scope: &scope,
                inferred_bucket,
                caller: spec.caller,
                status: raw.status,
                headers: &raw.headers,
                body: &raw.body,
                origin: ResponseOrigin::Wire,
                from_github_host: raw.from_github_host,
                now: response_now,
            });
        if let Some(rl) = rate_limit {
            tracing::warn!(
                caller = spec.caller,
                scope = %scope.label(),
                bucket = ?inferred_bucket,
                kind = ?rl.kind,
                retry_at = %rl.retry_at,
                "GitHub API returned rate limit"
            );
        }
        Ok(Response {
            status: raw.status,
            headers: raw.headers,
            body: raw.body,
            from_cache: false,
            rate_limit,
        })
    }

    async fn execute(
        &self,
        spec: &mut RequestSpec,
        url: &Url,
        if_none_match: Option<&str>,
    ) -> Result<RawResponse, ExecError> {
        match &self.0.transport {
            #[cfg(feature = "laravel-client")]
            Transport::Laravel => Box::pin(execute_laravel(spec, url, if_none_match)).await,
            Transport::Standalone {
                no_redirect,
                redirect_3,
            } => {
                if let Some(idle) = spec.idle_timeout {
                    let mut hardened =
                        orbit_http::HardenedClient::new(DEFAULT_CONNECT_TIMEOUT, idle);
                    if spec.max_https_redirects > 0 {
                        hardened = hardened.follow_https_redirects(spec.max_https_redirects);
                    }
                    let custom = hardened
                        .builder()
                        .user_agent(DEFAULT_USER_AGENT)
                        .build()
                        .map_err(|_| {
                            ExecError::Transport(ApiError::Transport { timeout: false })
                        })?;
                    Box::pin(execute_standalone(&custom, spec, url, if_none_match)).await
                } else if spec.max_https_redirects == 0 {
                    Box::pin(execute_standalone(no_redirect, spec, url, if_none_match)).await
                } else if spec.max_https_redirects == 3 {
                    Box::pin(execute_standalone(redirect_3, spec, url, if_none_match)).await
                } else {
                    let custom = orbit_http::HardenedClient::new(
                        DEFAULT_CONNECT_TIMEOUT,
                        spec.timeout.max(DEFAULT_READ_TIMEOUT),
                    )
                    .follow_https_redirects(spec.max_https_redirects)
                    .builder()
                    .user_agent(DEFAULT_USER_AGENT)
                    .build()
                    .map_err(|_| ExecError::Transport(ApiError::Transport { timeout: false }))?;
                    Box::pin(execute_standalone(&custom, spec, url, if_none_match)).await
                }
            }
        }
    }
}

struct InFlightGuard {
    inner: Arc<Inner>,
    scope: Scope,
    bucket: Bucket,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.inner
            .ledger
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .release_in_flight(&self.scope, self.bucket);
    }
}

fn cache_auth_key(token: Option<&str>, host: &str) -> String {
    match token.filter(|t| !t.is_empty()) {
        Some(t) => format!("tok:{:016x}", fingerprint(t)),
        None => format!("unauth:{}", host.to_ascii_lowercase()),
    }
}

fn looks_like_jwt(token: Option<&str>) -> bool {
    let Some(t) = token else {
        return false;
    };
    let mut parts = t.split('.');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(a), Some(b), Some(c), None)
            if a.starts_with("eyJ") && !b.is_empty() && !c.is_empty()
    )
}

struct RawResponse {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
    from_github_host: bool,
}

enum ExecError {
    Transport(ApiError),
    HeadersReceived {
        status: StatusCode,
        headers: HeaderMap,
        from_github_host: bool,
        error: ApiError,
    },
}

/// How much of an answer with `status` is read, and what happens to the rest.
///
/// The caller's limit is about the answer it asked for. An error page says why there is none: its status and headers
/// already decided that, so its body is cut short, never a reason to lose them. The start of it still shows a secondary
/// rate limit ([`ledger::SECONDARY_LIMIT_BODY`]).
fn body_limits(spec: &RequestSpec, status: StatusCode) -> (usize, BodyLimitMode) {
    if status.is_success() {
        (spec.body_limit, spec.body_limit_mode)
    } else {
        (
            spec.body_limit.max(ledger::SECONDARY_LIMIT_BODY),
            BodyLimitMode::Truncate,
        )
    }
}

#[cfg(feature = "laravel-client")]
async fn execute_laravel(
    spec: &mut RequestSpec,
    url: &Url,
    if_none_match: Option<&str>,
) -> Result<RawResponse, ExecError> {
    use laravel::http::client;

    let redirects = spec.max_https_redirects;
    let timeout = spec.timeout;
    let idle = spec.idle_timeout.unwrap_or(timeout);
    let mut req = client::request(spec.method.clone(), url.as_str())
        .configure_transport(move |transport| {
            let hardened = orbit_http::HardenedClient::new(DEFAULT_CONNECT_TIMEOUT, idle);
            if redirects > 0 {
                hardened.follow_https_redirects(redirects).apply(transport)
            } else {
                hardened.apply(transport)
            }
        })
        .header("Accept", &spec.accept)
        .header("X-GitHub-Api-Version", GITHUB_API_VERSION)
        .user_agent(DEFAULT_USER_AGENT);
    if let Ok(secs) = i64::try_from(timeout.as_secs().max(1)) {
        req = req.timeout(laravel::time::Span::new().seconds(secs));
    }
    if let Some(token) = &spec.bearer_token {
        req = req.token(token.as_str());
    }
    if let Some(etag) = if_none_match {
        req = req.header("If-None-Match", etag);
    }
    for (name, value) in &spec.headers {
        req = req.header(name, value);
    }
    if let Some(body) = spec.body.take() {
        let ct = spec
            .content_type
            .as_deref()
            .unwrap_or("application/octet-stream");
        req = req.body(body, ct);
    }

    let response = req.stream().await.map_err(|err| {
        ExecError::Transport(ApiError::Transport {
            timeout: err.is_timeout(),
        })
    })?;
    let status = response.status();
    let headers = response.headers().clone();
    // When redirects were permitted, only trust rate-limit headers if GitHub's own headers are present
    // or no redirect occurred (redirects to blob storage do not carry `x-github-request-id`).
    let from_github_host = redirects == 0 || headers.contains_key("x-github-request-id");
    let (body_limit, body_limit_mode) = body_limits(spec, status);
    let body = match body_limit_mode {
        BodyLimitMode::Reject => {
            let length = response
                .header("content-length")
                .and_then(|v| v.parse().ok());
            orbit_http::read_bounded_stream(length, response.chunks(), body_limit)
                .await
                .map_err(|err| {
                    let api_err = match err {
                        orbit_http::BodyError::TooLarge { limit } => {
                            ApiError::BodyTooLarge { limit }
                        }
                        orbit_http::BodyError::Transport(io_err) => ApiError::Transport {
                            timeout: io_err.is_timeout(),
                        },
                        _ => ApiError::Transport { timeout: false },
                    };
                    ExecError::HeadersReceived {
                        status,
                        headers: headers.clone(),
                        from_github_host,
                        error: api_err,
                    }
                })?
        }
        BodyLimitMode::Truncate => {
            use futures::StreamExt as _;
            let mut buf = Vec::new();
            let mut chunks = response.chunks();
            while let Some(chunk) = chunks.next().await {
                let chunk = chunk.map_err(|err| ExecError::HeadersReceived {
                    status,
                    headers: headers.clone(),
                    from_github_host,
                    error: ApiError::Transport {
                        timeout: err.is_timeout(),
                    },
                })?;
                let remaining = body_limit.saturating_sub(buf.len());
                if remaining == 0 {
                    break;
                }
                let take = chunk.len().min(remaining);
                buf.extend_from_slice(&chunk[..take]);
                if buf.len() >= body_limit {
                    break;
                }
            }
            buf
        }
    };
    Ok(RawResponse {
        status,
        headers,
        body,
        from_github_host,
    })
}

async fn execute_standalone(
    client: &reqwest::Client,
    spec: &mut RequestSpec,
    url: &Url,
    if_none_match: Option<&str>,
) -> Result<RawResponse, ExecError> {
    let mut req = client
        .request(spec.method.clone(), url.clone())
        .timeout(spec.timeout)
        .header("Accept", &spec.accept)
        .header("X-GitHub-Api-Version", GITHUB_API_VERSION);
    if let Some(token) = &spec.bearer_token {
        req = req.bearer_auth(token.as_str());
    }
    if let Some(etag) = if_none_match {
        req = req.header("If-None-Match", etag);
    }
    for (name, value) in &spec.headers {
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| ExecError::Transport(ApiError::InvalidRequest("invalid header name")))?;
        let header_value = HeaderValue::from_str(value)
            .map_err(|_| ExecError::Transport(ApiError::InvalidRequest("invalid header value")))?;
        req = req.header(header_name, header_value);
    }
    if let Some(body) = spec.body.take() {
        if let Some(ct) = &spec.content_type {
            req = req.header("Content-Type", ct);
        }
        req = req.body(body);
    }
    let response = req.send().await.map_err(|err| {
        ExecError::Transport(ApiError::Transport {
            timeout: err.is_timeout(),
        })
    })?;
    let status = response.status();
    let headers = response.headers().clone();
    let from_github_host = response.url().host_str() == url.host_str();
    let (body_limit, body_limit_mode) = body_limits(spec, status);
    let body = match body_limit_mode {
        BodyLimitMode::Reject => orbit_http::read_bounded_bytes(response, body_limit)
            .await
            .map_err(|err| {
                let api_err = match err {
                    orbit_http::BodyError::TooLarge { limit } => ApiError::BodyTooLarge { limit },
                    orbit_http::BodyError::Transport(io_err) => ApiError::Transport {
                        timeout: io_err.is_timeout(),
                    },
                    _ => ApiError::Transport { timeout: false },
                };
                ExecError::HeadersReceived {
                    status,
                    headers: headers.clone(),
                    from_github_host,
                    error: api_err,
                }
            })?,
        BodyLimitMode::Truncate => {
            let mut buf = Vec::new();
            let mut response = response;
            while let Some(chunk) =
                response
                    .chunk()
                    .await
                    .map_err(|err| ExecError::HeadersReceived {
                        status,
                        headers: headers.clone(),
                        from_github_host,
                        error: ApiError::Transport {
                            timeout: err.is_timeout(),
                        },
                    })?
            {
                let remaining = body_limit.saturating_sub(buf.len());
                if remaining == 0 {
                    break;
                }
                let take = chunk.len().min(remaining);
                buf.extend_from_slice(&chunk[..take]);
                if buf.len() >= body_limit {
                    break;
                }
            }
            buf
        }
    };
    Ok(RawResponse {
        status,
        headers,
        body,
        from_github_host,
    })
}
