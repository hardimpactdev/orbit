//! Shared per-installation GitHub rate-limit ledger, priority shedding, and per-caller accounting.

use std::collections::{BTreeMap, HashMap, VecDeque};

use chrono::{DateTime, TimeDelta, Utc};
use reqwest::{StatusCode, header::HeaderMap};
use serde::Serialize;
use sha2::{Digest as _, Sha256};

use crate::{Bucket, BudgetPolicy, Priority, RateLimit, RateLimitKind, Scope};

/// Maximum number of token-hash -> installation-ID bindings retained in memory.
const MAX_TOKEN_BINDINGS: usize = 256;

/// Maximum number of `(scope, bucket)` quota entries retained in memory.
const MAX_QUOTA_ENTRIES: usize = 128;

/// Maximum number of distinct caller labels tracked in memory.
const MAX_CALLERS: usize = 128;

/// Rolling window for per-caller request accounting (60 minutes in 1-minute buckets).
const WINDOW_MINUTES: i64 = 60;

/// Current rate-limit state observed from GitHub headers for one `(Scope, Bucket)`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct QuotaEntry {
    /// Quota scope (installation ID, token fingerprint, or unauthenticated host).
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
        let total = stats.sent + stats.cached_304 + stats.shed + stats.rate_limited + stats.errors;
        (total > 0).then_some(stats)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Ledger {
    token_installations: HashMap<u64, i64>,
    token_order: VecDeque<u64>,
    quotas: HashMap<(Scope, Bucket), QuotaEntry>,
    callers: BTreeMap<String, CallerWindow>,
}

/// Non-reversible 64-bit fingerprint of a bearer token used only as an in-memory map key.
pub(crate) fn fingerprint(token: &str) -> u64 {
    let digest = Sha256::digest(token.as_bytes());
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(bytes)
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
    pub(crate) origin: ResponseOrigin,
    pub(crate) now: DateTime<Utc>,
}

impl Ledger {
    pub(crate) fn clear_quotas(&mut self) {
        self.quotas.clear();
    }

    pub(crate) fn bind_token_installation(&mut self, token: &str, installation_id: i64) {
        if token.is_empty() || installation_id <= 0 {
            return;
        }
        let key = fingerprint(token);
        if !self.token_installations.contains_key(&key) {
            while self.token_installations.len() >= MAX_TOKEN_BINDINGS {
                let Some(oldest) = self.token_order.pop_front() else {
                    break;
                };
                self.token_installations.remove(&oldest);
            }
            self.token_order.push_back(key);
        }
        self.token_installations.insert(key, installation_id);
    }

    pub(crate) fn resolve_scope(
        &self,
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
                return Scope::Installation(id);
            }
            return Scope::Token(hash);
        }
        Scope::Unauthenticated(host.to_ascii_lowercase())
    }

    /// Pre-flight check before sending a request over the wire.
    pub(crate) fn check_admit(
        &mut self,
        scope: &Scope,
        bucket: Bucket,
        priority: Priority,
        policy: BudgetPolicy,
        caller: &str,
        now: DateTime<Utc>,
    ) -> Result<(), RateLimit> {
        let Some(entry) = self.quotas.get(&(scope.clone(), bucket)) else {
            return Ok(());
        };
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
        if !window_active {
            return Ok(());
        }
        let Some(remaining) = entry.remaining else {
            return Ok(());
        };
        let retry_at = entry
            .reset_at
            .filter(|reset| *reset > now)
            .unwrap_or_else(|| now + TimeDelta::minutes(1));
        let stated = entry.reset_at.is_some();
        if remaining == 0 {
            self.record_shed(caller, now);
            return Err(RateLimit {
                kind: RateLimitKind::Primary,
                retry_at,
                stated,
                priority_shed: false,
            });
        }
        let floor = match priority {
            Priority::Critical => 0,
            Priority::Interactive => policy.interactive_floor,
            Priority::Background => policy.background_floor,
        };
        if remaining < floor {
            self.record_shed(caller, now);
            return Err(RateLimit {
                kind: RateLimitKind::Primary,
                retry_at,
                stated,
                priority_shed: true,
            });
        }
        Ok(())
    }

    /// Updates the shared quota ledger and per-caller counters from a received GitHub response.
    /// Returns `Some(RateLimit)` when GitHub refused the call with a primary or secondary rate limit.
    pub(crate) fn record_response(&mut self, obs: &ResponseObservation<'_>) -> Option<RateLimit> {
        let bucket = header_str(obs.headers, "x-ratelimit-resource")
            .map_or(obs.inferred_bucket, Bucket::from_resource);
        let limit = header_u32(obs.headers, "x-ratelimit-limit");
        let remaining = header_u32(obs.headers, "x-ratelimit-remaining");
        let used = header_u32(obs.headers, "x-ratelimit-used");
        let reset_at = header_i64(obs.headers, "x-ratelimit-reset")
            .and_then(|secs| DateTime::from_timestamp(secs, 0));
        let retry_after = parse_retry_after(obs.headers, obs.now);

        let detected_limit =
            detect_rate_limit(obs.status, remaining, reset_at, retry_after, obs.now);

        if limit.is_some()
            || remaining.is_some()
            || used.is_some()
            || reset_at.is_some()
            || detected_limit.is_some()
        {
            let key = (obs.scope.clone(), bucket);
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
                scope: obs.scope.label(),
                bucket,
                limit: None,
                remaining: None,
                used: None,
                reset_at: None,
                secondary_retry_at: None,
                updated_at: obs.now,
            });
            if limit.is_some() {
                entry.limit = limit;
            }
            if remaining.is_some() {
                entry.remaining = remaining;
            }
            if used.is_some() {
                entry.used = used;
            }
            if reset_at.is_some() {
                entry.reset_at = reset_at;
            }
            if let Some(ref rl) = detected_limit {
                if rl.kind == RateLimitKind::Secondary {
                    entry.secondary_retry_at = Some(rl.retry_at);
                } else {
                    entry.remaining = Some(0);
                    entry.reset_at = Some(rl.retry_at);
                }
            } else if entry.secondary_retry_at.is_some_and(|at| at <= obs.now) {
                entry.secondary_retry_at = None;
            }
            entry.updated_at = obs.now;
        }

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
        return Some(now + TimeDelta::seconds(seconds.max(1)));
    }
    DateTime::parse_from_rfc2822(raw)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
        .filter(|dt| *dt > now)
}

fn detect_rate_limit(
    status: StatusCode,
    remaining: Option<u32>,
    reset_at: Option<DateTime<Utc>>,
    retry_after: Option<DateTime<Utc>>,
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
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Some(RateLimit {
            kind: RateLimitKind::Secondary,
            retry_at: now + TimeDelta::minutes(1),
            stated: false,
            priority_shed: false,
        });
    }
    None
}
