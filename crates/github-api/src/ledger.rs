//! Shared per-installation GitHub rate-limit ledger, in-flight reservation, priority shedding,
//! and rolling 60-minute per-caller accounting.

use std::collections::{BTreeMap, HashMap, VecDeque};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, TimeDelta, Utc};
use reqwest::{StatusCode, header::HeaderMap};
use serde::Serialize;
use sha2::{Digest as _, Sha256};

use crate::{Bucket, BudgetPolicy, Priority, RateLimit, RateLimitKind, Scope};

/// Maximum number of token-hash -> installation-ID bindings retained in memory.
const MAX_TOKEN_BINDINGS: usize = 1_024;

/// Maximum number of `(scope, bucket)` quota entries retained in memory.
const MAX_QUOTA_ENTRIES: usize = 128;

/// Maximum number of distinct caller labels tracked in memory.
const MAX_CALLERS: usize = 128;

/// Rolling window for per-caller request accounting (60 minutes in 1-minute buckets).
const WINDOW_MINUTES: i64 = 60;

/// Upper bound on server-supplied `Retry-After` or `x-ratelimit-reset` offsets (24 hours) so
/// malformed or hostile headers can neither panic `TimeDelta` nor stall a scope indefinitely.
const MAX_BACKOFF_SECS: i64 = 24 * 60 * 60;

/// Current rate-limit state observed from GitHub headers for one `(Scope, Bucket)`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct QuotaEntry {
    /// Quota scope (App ID, installation ID, token fingerprint, or unauthenticated host).
    pub scope: String,
    /// GitHub rate-limit bucket (`core`, `graphql`, `search`, `other`).
    pub bucket: Bucket,
    /// Total requests/points allowed per window, if GitHub reported it.
    pub limit: Option<u32>,
    /// Remaining requests/points in the current window, if GitHub reported it.
    pub remaining: Option<u32>,
    /// Requests/points consumed in the current window, if GitHub reported it.
    pub used: Option<u32>,
    /// When the current primary window resets, if GitHub reported it.
    pub reset_at: Option<DateTime<Utc>>,
    /// Active secondary rate-limit backoff deadline, if any.
    pub secondary_retry_at: Option<DateTime<Utc>>,
    /// Timestamp of the last response that updated this entry.
    pub updated_at: DateTime<Utc>,
}

/// Rolling 60-minute request accounting for one caller label.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CallerStats {
    /// Static caller label supplied on requests (e.g. `actions_observer`, `ext_tasks.pulls`).
    pub caller: String,
    /// Requests sent to GitHub over the rolling 60-minute window (excluding 304 cache hits).
    pub sent: u64,
    /// Conditional GET requests answered with `304 Not Modified` (0 GitHub quota cost).
    pub cached_304: u64,
    /// Requests shed pre-flight by priority budget reservation or active backoff.
    pub shed: u64,
    /// Responses from GitHub that returned a primary or secondary rate limit (`403`/`429`).
    pub rate_limited: u64,
    /// Transport failures or 5xx responses observed for this caller.
    pub errors: u64,
    /// Timestamp of the last recorded event for this caller.
    pub last_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, Default)]
struct MinuteCounts {
    minute: i64,
    sent: u64,
    cached_304: u64,
    shed: u64,
    rate_limited: u64,
    errors: u64,
}

#[derive(Debug, Clone)]
struct CallerWindow {
    buckets: VecDeque<MinuteCounts>,
    last_at: DateTime<Utc>,
}

impl CallerWindow {
    fn new(now: DateTime<Utc>) -> Self {
        Self {
            buckets: VecDeque::new(),
            last_at: now,
        }
    }

    fn current_mut(&mut self, now: DateTime<Utc>) -> &mut MinuteCounts {
        self.last_at = now;
        let minute = now.timestamp().div_euclid(60);
        let cutoff = minute - WINDOW_MINUTES;
        while self.buckets.front().is_some_and(|b| b.minute <= cutoff) {
            self.buckets.pop_front();
        }
        if self.buckets.back().is_none_or(|b| b.minute != minute) {
            self.buckets.push_back(MinuteCounts {
                minute,
                ..MinuteCounts::default()
            });
        }
        self.buckets
            .back_mut()
            .expect("just ensured current minute bucket exists")
    }

    fn summarize(&self, caller: &str, now: DateTime<Utc>) -> Option<CallerStats> {
        let cutoff = now.timestamp().div_euclid(60) - WINDOW_MINUTES;
        let mut stats = CallerStats {
            caller: caller.to_owned(),
            sent: 0,
            cached_304: 0,
            shed: 0,
            rate_limited: 0,
            errors: 0,
            last_at: self.last_at,
        };
        for bucket in &self.buckets {
            if bucket.minute > cutoff {
                stats.sent += bucket.sent;
                stats.cached_304 += bucket.cached_304;
                stats.shed += bucket.shed;
                stats.rate_limited += bucket.rate_limited;
                stats.errors += bucket.errors;
            }
        }
        let active = stats.sent > 0
            || stats.cached_304 > 0
            || stats.shed > 0
            || stats.rate_limited > 0
            || stats.errors > 0;
        active.then_some(stats)
    }
}

/// The unverified issuer groups quota observations only. It never authenticates a request
/// or lets two credentials share cached responses.
fn app_id(token: &str) -> Option<i64> {
    #[derive(serde::Deserialize)]
    struct Header {
        alg: String,
    }
    #[derive(serde::Deserialize)]
    struct Claims {
        iss: serde_json::Value,
    }

    if !crate::looks_like_jwt(Some(token)) {
        return None;
    }
    let mut parts = token.split('.');
    let header: Header =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts.next()?).ok()?).ok()?;
    if header.alg != "RS256" {
        return None;
    }
    let claims: Claims =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts.next()?).ok()?).ok()?;
    // The Hub signs a decimal string. GitHub App JWTs can also carry a JSON integer.
    let id = match claims.iss {
        serde_json::Value::String(s) if s.bytes().all(|b| b.is_ascii_digit()) => s.parse().ok()?,
        value => value.as_i64()?,
    };
    (id > 0).then_some(id)
}

/// Non-reversible 64-bit token fingerprint so raw bearer tokens are never stored in the ledger.
pub(crate) fn fingerprint(token: &str) -> u64 {
    let digest = Sha256::digest(token.as_bytes());
    u64::from_le_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ])
}

#[derive(Debug, Default)]
pub(crate) struct Ledger {
    token_installations: HashMap<u64, i64>,
    token_order: VecDeque<u64>,
    quotas: HashMap<(Scope, Bucket), QuotaEntry>,
    /// Scope-wide secondary backoff deadlines (GitHub applies secondary limits to the whole actor).
    scope_secondary: HashMap<Scope, DateTime<Utc>>,
    /// Active admitted in-flight wire requests per `(Scope, Bucket)` to prevent concurrent overspend.
    in_flight: HashMap<(Scope, Bucket), u32>,
    callers: BTreeMap<String, CallerWindow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResponseOrigin {
    Wire,
    Cached304,
}

pub(crate) struct ResponseObservation<'a> {
    pub(crate) scope: &'a Scope,
    pub(crate) inferred_bucket: Bucket,
    pub(crate) caller: &'a str,
    pub(crate) status: StatusCode,
    pub(crate) headers: &'a HeaderMap,
    pub(crate) body: &'a [u8],
    pub(crate) origin: ResponseOrigin,
    /// Whether the final response came from the GitHub API host (false if redirected to storage).
    pub(crate) from_github_host: bool,
    pub(crate) now: DateTime<Utc>,
}

impl Ledger {
    pub(crate) fn clear_quotas(&mut self) {
        self.quotas.clear();
        self.scope_secondary.clear();
        self.in_flight.clear();
    }

    pub(crate) fn bind_token_installation(&mut self, token: &str, installation_id: i64) {
        if token.is_empty() || installation_id <= 0 {
            return;
        }
        let key = fingerprint(token);
        if self.token_installations.contains_key(&key) {
            self.token_order.retain(|existing| *existing != key);
        } else {
            while self.token_installations.len() >= MAX_TOKEN_BINDINGS {
                let Some(oldest) = self.token_order.pop_front() else {
                    break;
                };
                self.token_installations.remove(&oldest);
            }
        }
        self.token_order.push_back(key);
        self.token_installations.insert(key, installation_id);
    }

    pub(crate) fn resolve_scope(
        &mut self,
        explicit_installation: Option<i64>,
        token: Option<&str>,
        host: &str,
    ) -> Scope {
        if let Some(id) = explicit_installation.filter(|id| *id > 0) {
            return Scope::Installation(id);
        }
        if let Some(token) = token.filter(|t| !t.is_empty()) {
            let hash = fingerprint(token);
            if let Some(&id) = self.token_installations.get(&hash) {
                self.token_order.retain(|existing| *existing != hash);
                self.token_order.push_back(hash);
                return Scope::Installation(id);
            }
            return app_id(token).map_or(Scope::Token(hash), Scope::App);
        }
        Scope::Unauthenticated(host.to_ascii_lowercase())
    }

    /// Pre-flight check + atomic in-flight reservation before sending a request over the wire.
    ///
    /// On `Ok(())`, the caller MUST call [`Self::release_in_flight`] once the wire request finishes
    /// or is cancelled.
    pub(crate) fn check_and_reserve(
        &mut self,
        scope: &Scope,
        bucket: Bucket,
        priority: Priority,
        policy: BudgetPolicy,
        caller: &str,
        now: DateTime<Utc>,
    ) -> Result<(), RateLimit> {
        // Scope-wide secondary backoff blocks all buckets and all priorities for this actor.
        if let Some(&until) = self.scope_secondary.get(scope) {
            if until > now {
                self.record_shed(caller, now);
                return Err(RateLimit {
                    kind: RateLimitKind::Secondary,
                    retry_at: until,
                    stated: true,
                    priority_shed: false,
                });
            }
            self.scope_secondary.remove(scope);
        }

        let key = (scope.clone(), bucket);
        if let Some(entry) = self.quotas.get(&key) {
            if let Some(until) = entry.secondary_retry_at.filter(|at| *at > now) {
                self.record_shed(caller, now);
                return Err(RateLimit {
                    kind: RateLimitKind::Secondary,
                    retry_at: until,
                    stated: true,
                    priority_shed: false,
                });
            }
            let window_active = entry.reset_at.is_none_or(|reset| reset > now);
            if window_active && let Some(remaining) = entry.remaining {
                let active_in_flight = self.in_flight.get(&key).copied().unwrap_or(0);
                let effective_remaining = remaining.saturating_sub(active_in_flight);
                let retry_at = entry
                    .reset_at
                    .filter(|reset| *reset > now)
                    .unwrap_or_else(|| now + TimeDelta::minutes(1));
                let stated = entry.reset_at.is_some();

                if effective_remaining == 0 {
                    self.record_shed(caller, now);
                    return Err(RateLimit {
                        kind: RateLimitKind::Primary,
                        retry_at,
                        stated,
                        priority_shed: false,
                    });
                }

                let floor = effective_floor(priority, policy, entry.limit);
                if effective_remaining < floor {
                    self.record_shed(caller, now);
                    return Err(RateLimit {
                        kind: RateLimitKind::Primary,
                        retry_at,
                        stated,
                        priority_shed: true,
                    });
                }
            }
        }

        let slot = self.in_flight.entry(key).or_insert(0);
        *slot = slot.saturating_add(1);
        Ok(())
    }

    pub(crate) fn release_in_flight(&mut self, scope: &Scope, bucket: Bucket) {
        let key = (scope.clone(), bucket);
        if let Some(count) = self.in_flight.get_mut(&key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.in_flight.remove(&key);
            }
        }
    }

    /// Updates the shared quota ledger and per-caller counters from a received GitHub response.
    /// Returns `Some(RateLimit)` when GitHub refused the call with a primary or secondary rate limit.
    pub(crate) fn record_response(&mut self, obs: &ResponseObservation<'_>) -> Option<RateLimit> {
        let detected_limit = if obs.from_github_host {
            let bucket = resolve_record_bucket(obs.headers, obs.inferred_bucket);
            let limit = header_u32(obs.headers, "x-ratelimit-limit");
            let remaining = header_u32(obs.headers, "x-ratelimit-remaining");
            let used = header_u32(obs.headers, "x-ratelimit-used");
            let reset_at = header_i64(obs.headers, "x-ratelimit-reset")
                .and_then(|secs| DateTime::from_timestamp(secs, 0))
                .map(|dt| clamp_future(dt, obs.now));
            let retry_after = parse_retry_after(obs.headers, obs.now);

            let detected = detect_rate_limit(
                obs.status,
                remaining,
                reset_at,
                retry_after,
                obs.body,
                obs.now,
            );

            if limit.is_some()
                || remaining.is_some()
                || used.is_some()
                || reset_at.is_some()
                || detected.is_some()
            {
                let update = QuotaUpdate {
                    limit,
                    remaining,
                    used,
                    reset_at,
                    detected,
                    now: obs.now,
                };
                self.upsert_quota(obs.scope, bucket, update);
                // If GitHub reported a resource bucket different from our inferred bucket, mirror
                // active refusals onto the inferred bucket too so pre-flight admission never misses it.
                if bucket != obs.inferred_bucket && detected.is_some() {
                    self.upsert_quota(obs.scope, obs.inferred_bucket, update);
                }
            }
            if let Some(rl) = detected
                && rl.kind == RateLimitKind::Secondary
            {
                let entry = self
                    .scope_secondary
                    .entry(obs.scope.clone())
                    .or_insert(rl.retry_at);
                if rl.retry_at > *entry {
                    *entry = rl.retry_at;
                }
            }
            detected
        } else {
            None
        };

        let counts = self.caller_mut(obs.caller, obs.now);
        match obs.origin {
            ResponseOrigin::Cached304 => counts.cached_304 += 1,
            ResponseOrigin::Wire => counts.sent += 1,
        }
        if detected_limit.is_some() {
            counts.rate_limited += 1;
        } else if obs.status.is_server_error() {
            counts.errors += 1;
        }
        detected_limit
    }

    fn upsert_quota(&mut self, scope: &Scope, bucket: Bucket, update: QuotaUpdate) {
        let QuotaUpdate {
            limit,
            remaining,
            used,
            reset_at,
            detected,
            now,
        } = update;
        let key = (scope.clone(), bucket);
        if self.quotas.len() >= MAX_QUOTA_ENTRIES
            && !self.quotas.contains_key(&key)
            && let Some(oldest_key) = self
                .quotas
                .iter()
                .min_by_key(|(_, entry)| entry.updated_at)
                .map(|(k, _)| k.clone())
        {
            self.quotas.remove(&oldest_key);
        }
        let entry = self.quotas.entry(key).or_insert_with(|| QuotaEntry {
            scope: scope.label(),
            bucket,
            limit: None,
            remaining: None,
            used: None,
            reset_at: None,
            secondary_retry_at: None,
            updated_at: now,
        });

        let same_window = match (entry.reset_at, reset_at) {
            (Some(old), Some(new)) => old == new,
            (Some(old), None) => old > now,
            (None, Some(_)) => false,
            (None, None) => true,
        };
        let older_window = match (entry.reset_at, reset_at) {
            (Some(old), Some(new)) => new < old,
            _ => false,
        };

        if !older_window {
            if let Some(l) = limit {
                entry.limit = Some(l);
            }
            if let Some(r) = remaining {
                entry.remaining = Some(if same_window {
                    entry.remaining.map_or(r, |prev| prev.min(r))
                } else {
                    r
                });
            }
            if let Some(u) = used {
                entry.used = Some(if same_window {
                    entry.used.map_or(u, |prev| prev.max(u))
                } else {
                    u
                });
            }
            if let Some(reset) = reset_at {
                entry.reset_at = Some(reset);
            } else if entry.remaining == Some(0) && entry.reset_at.is_none() {
                // Pin a concrete retry deadline once so a missing reset header does not slide forever.
                entry.reset_at = Some(now + TimeDelta::minutes(1));
            }
        }

        if let Some(rl) = detected {
            if rl.kind == RateLimitKind::Secondary {
                let next = entry
                    .secondary_retry_at
                    .map_or(rl.retry_at, |prev| prev.max(rl.retry_at));
                entry.secondary_retry_at = Some(next);
            } else {
                entry.remaining = Some(0);
                let next = entry
                    .reset_at
                    .map_or(rl.retry_at, |prev| prev.max(rl.retry_at));
                entry.reset_at = Some(next);
            }
        } else if entry.secondary_retry_at.is_some_and(|at| at <= now) {
            entry.secondary_retry_at = None;
        }
        entry.updated_at = now;
    }

    pub(crate) fn record_error(&mut self, caller: &str, now: DateTime<Utc>) {
        self.caller_mut(caller, now).errors += 1;
    }

    fn record_shed(&mut self, caller: &str, now: DateTime<Utc>) {
        self.caller_mut(caller, now).shed += 1;
    }

    fn caller_mut(&mut self, caller: &str, now: DateTime<Utc>) -> &mut MinuteCounts {
        if !self.callers.contains_key(caller)
            && self.callers.len() >= MAX_CALLERS
            && let Some(oldest) = self
                .callers
                .iter()
                .min_by_key(|(_, w)| w.last_at)
                .map(|(k, _)| k.clone())
        {
            self.callers.remove(&oldest);
        }
        self.callers
            .entry(caller.to_owned())
            .or_insert_with(|| CallerWindow::new(now))
            .current_mut(now)
    }

    pub(crate) fn snapshot(&self, now: DateTime<Utc>) -> (Vec<QuotaEntry>, Vec<CallerStats>) {
        let mut quotas: Vec<QuotaEntry> = self.quotas.values().cloned().collect();
        quotas.sort_by(|a, b| a.scope.cmp(&b.scope).then_with(|| a.bucket.cmp(&b.bucket)));
        let mut callers: Vec<CallerStats> = self
            .callers
            .iter()
            .filter_map(|(name, window)| window.summarize(name, now))
            .collect();
        callers.sort_by(|a, b| {
            b.sent
                .cmp(&a.sent)
                .then_with(|| b.shed.cmp(&a.shed))
                .then_with(|| a.caller.cmp(&b.caller))
        });
        (quotas, callers)
    }
}

#[derive(Clone, Copy)]
struct QuotaUpdate {
    limit: Option<u32>,
    remaining: Option<u32>,
    used: Option<u32>,
    reset_at: Option<DateTime<Utc>>,
    detected: Option<RateLimit>,
    now: DateTime<Utc>,
}

/// Scales priority floors proportionally to the observed bucket limit (capped at the configured
/// absolute floors) so small buckets such as unauthenticated REST (60/hr) or Search (30/min) stay
/// usable instead of shedding every non-critical request after the very first call.
fn effective_floor(priority: Priority, policy: BudgetPolicy, limit: Option<u32>) -> u32 {
    match priority {
        Priority::Critical => 0,
        Priority::Interactive => match limit {
            Some(lim) if lim > 0 => policy.interactive_floor.min(lim.saturating_mul(5) / 100),
            _ => policy.interactive_floor,
        },
        Priority::Background => match limit {
            Some(lim) if lim > 0 => policy.background_floor.min(lim.saturating_mul(20) / 100),
            _ => policy.background_floor,
        },
    }
}

fn resolve_record_bucket(headers: &HeaderMap, inferred: Bucket) -> Bucket {
    match header_str(headers, "x-ratelimit-resource").map(Bucket::from_resource) {
        Some(Bucket::Core) => Bucket::Core,
        Some(Bucket::GraphQl) => Bucket::GraphQl,
        Some(Bucket::Search) => Bucket::Search,
        // Keep unknown/named resources aligned with the inferred admission bucket so recorded
        // limits are always consulted on pre-flight admission.
        Some(Bucket::Other) | None => inferred,
    }
}

fn clamp_future(target: DateTime<Utc>, now: DateTime<Utc>) -> DateTime<Utc> {
    let max_dt = now + TimeDelta::seconds(MAX_BACKOFF_SECS);
    target.min(max_dt)
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn header_u32(headers: &HeaderMap, name: &str) -> Option<u32> {
    header_str(headers, name).and_then(|s| s.parse().ok())
}

fn header_i64(headers: &HeaderMap, name: &str) -> Option<i64> {
    header_str(headers, name).and_then(|s| s.parse().ok())
}

fn parse_retry_after(headers: &HeaderMap, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let raw = header_str(headers, "retry-after")?;
    if let Ok(seconds) = raw.parse::<i64>() {
        let clamped = seconds.clamp(1, MAX_BACKOFF_SECS);
        return Some(now + TimeDelta::seconds(clamped));
    }
    DateTime::parse_from_rfc2822(raw)
        .ok()
        .map(|dt| clamp_future(dt.with_timezone(&Utc), now))
        .filter(|dt| *dt > now)
}

/// The longest body searched for a secondary rate limit.
pub(crate) const SECONDARY_LIMIT_BODY: usize = 32 * 1024;

fn body_indicates_secondary_limit(body: &[u8]) -> bool {
    if body.is_empty() || body.len() > SECONDARY_LIMIT_BODY {
        return false;
    }
    let Ok(text) = std::str::from_utf8(body) else {
        return false;
    };
    let lower = text.to_ascii_lowercase();
    lower.contains("secondary rate limit")
        || lower.contains("exceeded a secondary")
        || lower.contains("abuse detection")
}

fn detect_rate_limit(
    status: StatusCode,
    remaining: Option<u32>,
    reset_at: Option<DateTime<Utc>>,
    retry_after: Option<DateTime<Utc>>,
    body: &[u8],
    now: DateTime<Utc>,
) -> Option<RateLimit> {
    if !matches!(
        status,
        StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
    ) {
        return None;
    }
    if let Some(until) = retry_after {
        return Some(RateLimit {
            kind: RateLimitKind::Secondary,
            retry_at: until,
            stated: true,
            priority_shed: false,
        });
    }
    if remaining == Some(0) {
        let (retry_at, stated) = match reset_at.filter(|at| *at > now) {
            Some(at) => (at, true),
            None => (now + TimeDelta::minutes(1), false),
        };
        return Some(RateLimit {
            kind: RateLimitKind::Primary,
            retry_at,
            stated,
            priority_shed: false,
        });
    }
    if status == StatusCode::TOO_MANY_REQUESTS || body_indicates_secondary_limit(body) {
        return Some(RateLimit {
            kind: RateLimitKind::Secondary,
            retry_at: now + TimeDelta::minutes(1),
            stated: false,
            priority_shed: false,
        });
    }
    None
}
