//! Pure normalization of GitHub pull request GraphQL/REST payloads into canonical Conn/Orbit JSON shapes.

use serde_json::{Value, json};

use crate::wire::PullRequestCheckCounts;

/// Percent-encodes a single URI path or query component (RFC 3986 unreserved bytes pass through).
#[must_use]
pub fn encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Returns a JSON array slice, or an empty slice if `value` is `None` or not an array.
#[must_use]
pub fn array(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// Returns the GraphQL `nodes` array from a connection object.
#[must_use]
pub fn nodes(value: &Value) -> &[Value] {
    array(value.get("nodes"))
}

/// Returns a string property from a JSON object, or `""` when missing or non-string.
#[must_use]
pub fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Trims an optional JSON string, returning `Value::Null` when absent or blank.
#[must_use]
pub fn trimmed(value: Option<&Value>) -> Value {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or(Value::Null, |s| json!(s))
}

/// Extracts `pageInfo.endCursor` when `pageInfo.hasNextPage` is `true`.
#[must_use]
pub fn cursor(value: &Value) -> Value {
    if value.pointer("/pageInfo/hasNextPage") == Some(&Value::Bool(true)) {
        trimmed(value.pointer("/pageInfo/endCursor"))
    } else {
        Value::Null
    }
}

/// Normalizes a pull request state (`"open"`, `"closed"`, or `"merged"`).
#[must_use]
pub fn state(raw: &Value) -> &'static str {
    if !trimmed(raw.get("mergedAt")).is_null() {
        return "merged";
    }
    match text(raw, "state").trim().to_uppercase().as_str() {
        "MERGED" => "merged",
        "CLOSED" => "closed",
        _ => "open",
    }
}

/// Normalizes a GitHub actor object (`login`, `name`, `avatarUrl`, and optional `isBot`).
#[must_use]
pub fn actor(raw: Option<&Value>, host: &str) -> Value {
    let Some(raw) = raw else {
        return Value::Null;
    };
    let login = trimmed(raw.get("login"));
    if login.is_null() {
        return Value::Null;
    }
    let mut actor = json!({
        "login": login,
        "name": trimmed(raw.get("name")),
        "avatarUrl": trimmed(raw.get("avatarUrl")),
    });
    if actor.get("avatarUrl").is_none_or(Value::is_null) {
        let name = login.as_str().unwrap_or("");
        if (1..=39).contains(&name.len())
            && name
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            actor["avatarUrl"] = json!(format!(
                "https://{host}/{}.png?size=80",
                encode_component(name)
            ));
        }
    }
    if text(raw, "__typename") == "Bot" {
        actor["isBot"] = json!(true);
    }
    actor
}

/// Normalizes GitHub's `mergeable` field into `"mergeable"`, `"conflicting"`, or `"unknown"`.
#[must_use]
pub fn mergeability(raw: &Value) -> &'static str {
    match text(raw, "mergeable").trim().to_uppercase().as_str() {
        "MERGEABLE" => "mergeable",
        "CONFLICTING" => "conflicting",
        _ => "unknown",
    }
}

/// Computes the canonical review decision (`"approved"`, `"changes-requested"`, `"review-required"`, or `null`).
#[must_use]
pub fn review_decision(raw: &Value) -> Value {
    let base = match text(raw, "reviewDecision").trim().to_uppercase().as_str() {
        "APPROVED" => Some("approved"),
        "CHANGES_REQUESTED" => Some("changes-requested"),
        "REVIEW_REQUIRED" => Some("review-required"),
        _ => None,
    };
    if matches!(base, Some("approved" | "changes-requested")) {
        return json!(base);
    }
    let reviews = nodes(raw.get("latestReviews").unwrap_or(&Value::Null));
    if reviews.iter().any(|r| {
        r.get("isMinimized") != Some(&Value::Bool(true)) && text(r, "state") == "CHANGES_REQUESTED"
    }) {
        json!("changes-requested")
    } else if base.is_none()
        && reviews.iter().any(|r| {
            r.get("isMinimized") != Some(&Value::Bool(true)) && text(r, "state") == "APPROVED"
        })
    {
        json!("approved")
    } else {
        json!(base)
    }
}

/// Normalizes a GraphQL `labels` connection into `[{ name, color, description }]`.
#[must_use]
pub fn labels(raw: &Value) -> Vec<Value> {
    nodes(raw)
        .iter()
        .filter(|l| !trimmed(l.get("name")).is_null())
        .map(|l| {
            json!({
                "name": trimmed(l.get("name")),
                "color": trimmed(l.get("color")),
                "description": trimmed(l.get("description")),
            })
        })
        .collect()
}

/// Normalizes optional stacked-PR metadata when present.
#[must_use]
pub fn stack(raw: &Value) -> Option<Value> {
    let s = raw.get("stack").filter(|v| !v.is_null())?;
    let entry = raw.get("stackEntry").filter(|v| !v.is_null())?;
    Some(json!({
        "number": s.get("number"),
        "size": s.get("size"),
        "base": s.get("baseRefName"),
        "position": entry.get("position"),
    }))
}

/// Normalizes a pull request GraphQL summary node into Conn's canonical summary shape.
#[must_use]
pub fn summary(raw: &Value, host: &str) -> Value {
    let mut value = json!({
        "number": raw.get("number"),
        "title": raw.get("title"),
        "url": raw.get("url"),
        "headBranch": raw.get("headRefName"),
        "baseBranch": raw.get("baseRefName"),
        "state": state(raw),
        "isDraft": raw.get("isDraft"),
        "closedAt": trimmed(raw.get("closedAt")),
        "mergedAt": trimmed(raw.get("mergedAt")),
        "updatedAt": raw.get("updatedAt"),
        "author": actor(raw.get("author"), host),
        "additions": raw.get("additions"),
        "deletions": raw.get("deletions"),
        "changedFiles": raw.get("changedFiles"),
        "reviewDecision": review_decision(raw),
        "checksState": rollup(
            &nodes(raw.get("commits").unwrap_or(&Value::Null))
                .iter()
                .filter_map(|n| n.pointer("/commit/statusCheckRollup/state"))
                .map(|s| check_status(&json!({"state": s})))
                .collect::<Vec<_>>()
        ),
        "mergeability": mergeability(raw),
    });
    if raw.get("stack").is_some() {
        value["stack"] = stack(raw).unwrap_or(Value::Null);
    }
    value
}

/// Normalizes a single check run / status context status string.
#[must_use]
pub fn check_status(raw: &Value) -> &'static str {
    let status = text(raw, "status").trim().to_uppercase();
    if !status.is_empty() && status != "COMPLETED" {
        return "pending";
    }
    match raw
        .get("conclusion")
        .filter(|v| !v.is_null())
        .or_else(|| raw.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_uppercase()
        .as_str()
    {
        "SUCCESS" => "success",
        "ACTION_REQUIRED" => "action-required",
        "FAILURE" | "ERROR" | "TIMED_OUT" | "STARTUP_FAILURE" => "failure",
        "CANCELLED" => "cancelled",
        "SKIPPED" => "skipped",
        "PENDING" | "EXPECTED" => "pending",
        _ => "neutral",
    }
}

/// Reduces a slice of normalized check statuses to `"failing"`, `"pending"`, `"passing"`, or `null`.
#[must_use]
pub fn rollup(statuses: &[&str]) -> Value {
    if statuses
        .iter()
        .any(|s| matches!(*s, "failure" | "cancelled"))
    {
        json!("failing")
    } else if statuses
        .iter()
        .any(|s| matches!(*s, "pending" | "action-required"))
    {
        json!("pending")
    } else if statuses.contains(&"success") {
        json!("passing")
    } else {
        Value::Null
    }
}

/// The head commit's checks in one GitHub answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeadChecks {
    /// The answer does not say which checks the head commit has.
    Missing,
    /// GitHub answered; both are `None` when the head commit has no checks.
    Known {
        /// `passing`, `failing` or `pending`.
        state: Option<String>,
        /// Passed and total checks.
        counts: Option<PullRequestCheckCounts>,
    },
}

/// Reads the head commit's check rollup from a pull request summary node.
///
/// GitHub answers `null` for a commit without checks, and also for a rollup it could not resolve, which it reports in
/// the answer's `errors`. `partial` says that the answer carried errors, so a `null` rollup proves nothing.
#[must_use]
pub fn head_checks(raw: &Value, partial: bool) -> HeadChecks {
    let Some(commit) = raw
        .pointer("/commits/nodes/0/commit")
        .filter(|commit| text(commit, "oid") == text(raw, "headRefOid"))
    else {
        return HeadChecks::Missing;
    };
    let none = HeadChecks::Known {
        state: None,
        counts: None,
    };
    let rollup_node = match commit.get("statusCheckRollup") {
        None => return HeadChecks::Missing,
        Some(Value::Null) if partial => return HeadChecks::Missing,
        Some(Value::Null) => return none,
        Some(node) => node,
    };
    let runs = count_states(rollup_node.pointer("/contexts/checkRunCountsByState"));
    let statuses = count_states(rollup_node.pointer("/contexts/statusContextCountsByState"));
    let (Some(runs), Some(statuses)) = (runs, statuses) else {
        return HeadChecks::Missing;
    };
    let counts = PullRequestCheckCounts {
        passed: runs.passed + statuses.passed,
        total: runs.total + statuses.total,
    };
    if counts.total == 0 {
        return none;
    }
    HeadChecks::Known {
        state: rollup(&[check_status(rollup_node)])
            .as_str()
            .map(str::to_owned),
        counts: Some(counts),
    }
}

/// Sums one `…CountsByState` list, or `None` when the list or one of its entries is missing.
fn count_states(list: Option<&Value>) -> Option<PullRequestCheckCounts> {
    let mut counts = PullRequestCheckCounts {
        passed: 0,
        total: 0,
    };
    for entry in list?.as_array()? {
        let count = entry.get("count")?.as_i64()?;
        counts.total += count;
        if matches!(
            entry.get("state")?.as_str()?,
            "SUCCESS" | "NEUTRAL" | "SKIPPED"
        ) {
            counts.passed += count;
        }
    }
    Some(counts)
}

/// Where a pull request stands in the merge queue of its base branch, as one GitHub answer tells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeQueue {
    /// The answer does not say. This never means that the pull request left the queue.
    Missing,
    /// It is in no queue.
    Out,
    /// It is queued, at the position GitHub gives it.
    Queued(i64),
}

impl MergeQueue {
    /// Whether it is queued, or `None` when unknown.
    #[must_use]
    pub const fn is_queued(self) -> Option<bool> {
        match self {
            Self::Missing => None,
            Self::Out => Some(false),
            Self::Queued(_) => Some(true),
        }
    }

    /// GitHub's position while it is queued.
    #[must_use]
    pub const fn position(self) -> Option<i64> {
        match self {
            Self::Queued(position) => Some(position),
            Self::Missing | Self::Out => None,
        }
    }
}

/// Reads the merge queue facts from a pull request node.
///
/// A closed or merged pull request is in no queue. For an open one, `withheld` says that GitHub could not resolve these
/// fields, so neither a `false` nor a `null` proves an exit. Fields that contradict each other prove nothing either.
#[must_use]
pub fn merge_queue(raw: &Value, withheld: bool) -> MergeQueue {
    if state(raw) != "open" {
        return MergeQueue::Out;
    }
    if withheld {
        return MergeQueue::Missing;
    }
    match (
        raw.get("isInMergeQueue").and_then(Value::as_bool),
        raw.get("mergeQueueEntry"),
    ) {
        (Some(false), Some(Value::Null)) => MergeQueue::Out,
        (Some(true), Some(entry)) => entry
            .get("position")
            .and_then(Value::as_i64)
            .map_or(MergeQueue::Missing, MergeQueue::Queued),
        _ => MergeQueue::Missing,
    }
}

/// Deduplicates, disambiguates workflow names, and sorts check runs/status contexts (failures first).
#[must_use]
pub fn checks(raw: &[Value]) -> Vec<Value> {
    let mut kept: Vec<(String, String, Value)> = Vec::new();
    for check in raw {
        let name = trimmed(check.get("name"));
        let name = if name.is_null() {
            trimmed(check.get("context"))
        } else {
            name
        };
        let Some(name) = name.as_str() else {
            continue;
        };
        let workflow = check
            .get("workflowName")
            .and_then(Value::as_str)
            .or_else(|| {
                check
                    .pointer("/checkSuite/workflowRun/workflow/name")
                    .and_then(Value::as_str)
            })
            .unwrap_or("");
        let key = format!("{workflow}\0{name}");
        let status = check_status(check);
        let real_at = |key| {
            check
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "0001-01-01T00:00:00Z")
        };
        let at = if status == "pending" {
            "9999-12-31T23:59:59Z"
        } else {
            real_at("completedAt")
                .or_else(|| real_at("startedAt"))
                .unwrap_or("")
        };
        let mut value = json!({
            "name": name,
            "status": status,
            "description": trimmed(check.get("description")),
            "url": if trimmed(check.get("detailsUrl")).is_null() {
                trimmed(check.get("targetUrl"))
            } else {
                trimmed(check.get("detailsUrl"))
            },
        });
        for key in ["startedAt", "completedAt"] {
            if let Some(timestamp) = real_at(key) {
                value[key] = json!(timestamp);
            }
        }
        if let Some(required) = check.get("isRequired").filter(|v| v.is_boolean()) {
            value["required"] = required.clone();
        }
        if let Some(entry) = kept.iter_mut().find(|(k, _, _)| k == &key) {
            if at_least_as_new(at, &entry.1) {
                entry.1 = at.into();
                entry.2 = value;
            }
        } else {
            kept.push((key, at.into(), value));
        }
    }
    let names: Vec<String> = kept
        .iter()
        .map(|(_, _, c)| text(c, "name").into())
        .collect();
    let mut result: Vec<Value> = kept
        .into_iter()
        .map(|(key, _, mut check)| {
            let name = text(&check, "name");
            let workflow = key.split('\0').next().unwrap_or("");
            if !workflow.is_empty() && names.iter().filter(|n| n.as_str() == name).count() > 1 {
                check["name"] = json!(format!("{workflow} / {name}"));
            }
            check
        })
        .collect();
    result.sort_by_key(|c| !matches!(text(c, "status"), "failure" | "cancelled"));
    result
}

/// Parses an ISO-8601 timestamp string to UTC epoch milliseconds.
#[must_use]
pub fn millis_from_iso(text: &str) -> Option<i64> {
    if let Some(sign @ (b'+' | b'-')) = text.as_bytes().first().copied() {
        let year: i64 = text.get(1..7)?.parse().ok()?;
        if !text.get(1..7)?.bytes().all(|b| b.is_ascii_digit()) || (sign == b'-' && year == 0) {
            return None;
        }
        let year = if sign == b'-' { -year } else { year };
        let stand_in = 2000 + year.rem_euclid(400);
        let cycles = (year - stand_in) / 400;
        let base = millis_from_iso(&format!("{stand_in}{}", text.get(7..)?))?;
        return base.checked_add(cycles.checked_mul(146_097 * 86_400_000)?);
    }
    let bytes = text.as_bytes();
    let digits = |from: usize, len: usize| -> Option<i64> {
        let part = bytes.get(from..from + len)?;
        part.iter().try_fold(0i64, |n, b| {
            b.is_ascii_digit().then(|| n * 10 + i64::from(b - b'0'))
        })
    };
    let at = |i: usize, expected: &[u8]| bytes.get(i).is_some_and(|b| expected.contains(b));
    if !(at(4, b"-") && at(7, b"-") && at(10, b"Tt") && at(13, b":") && at(16, b":")) {
        return None;
    }
    let (y, m, d) = (digits(0, 4)?, digits(5, 2)?, digits(8, 2)?);
    let (h, mi, s) = (digits(11, 2)?, digits(14, 2)?, digits(17, 2)?);
    if !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) || h > 23 || mi > 59 || s > 59 {
        return None;
    }
    let mut i = 19;
    let mut ms = 0;
    if at(i, b".") {
        let start = i + 1;
        i = start;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == start {
            return None;
        }
        let kept = (i - start).min(3);
        ms = digits(start, kept)? * 10_i64.pow(3 - kept as u32);
    }
    let offset_minutes = match bytes.get(i..)? {
        b"Z" | b"z" => 0,
        [sign @ (b'+' | b'-'), _, _, b':', _, _] => {
            let (oh, om) = (digits(i + 1, 2)?, digits(i + 4, 2)?);
            if oh > 23 || om > 59 {
                return None;
            }
            let minutes = oh * 60 + om;
            if *sign == b'-' { -minutes } else { minutes }
        }
        _ => return None,
    };
    let days = days_from_civil(y, m, d);
    let minutes = days
        .checked_mul(1440)?
        .checked_add(h * 60 + mi)?
        .checked_sub(offset_minutes)?;
    minutes.checked_mul(60_000)?.checked_add(s * 1000 + ms)
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        2 if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn at_least_as_new(candidate: &str, kept: &str) -> bool {
    let (Some(candidate_at), Some(kept_at)) = (millis_from_iso(candidate), millis_from_iso(kept))
    else {
        return candidate >= kept;
    };
    if candidate_at != kept_at {
        return candidate_at > kept_at;
    }
    let fraction = |value: &str| {
        value
            .split_once('.')
            .map(|(_, v)| {
                v.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
            })
            .unwrap_or_default()
    };
    let mut left = fraction(candidate);
    let mut right = fraction(kept);
    let length = left.len().max(right.len());
    left.extend(std::iter::repeat_n('0', length - left.len()));
    right.extend(std::iter::repeat_n('0', length - right.len()));
    left >= right
}

/// Normalizes reaction groups on an issue comment, review, or review comment.
///
/// When `viewer` is empty (installation-token read), `viewerHasReacted` is always `false`.
#[must_use]
pub fn reactions(raw: &Value, viewer: &str) -> Vec<Value> {
    array(raw.get("reactionGroups"))
        .iter()
        .filter_map(|group| {
            let content = match text(group, "content").trim().to_uppercase().as_str() {
                "THUMBS_UP" => "thumbs-up",
                "THUMBS_DOWN" => "thumbs-down",
                "LAUGH" => "laugh",
                "HOORAY" => "hooray",
                "CONFUSED" => "confused",
                "HEART" => "heart",
                "ROCKET" => "rocket",
                "EYES" => "eyes",
                _ => return None,
            };
            let reactors = group.get("reactors").unwrap_or(&Value::Null);
            let logins: Vec<&str> = nodes(reactors)
                .iter()
                .map(|r| text(r, "login").trim())
                .filter(|s| !s.is_empty())
                .collect();
            let count = reactors
                .get("totalCount")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .max(logins.len() as u64);
            if count == 0 {
                return None;
            }
            Some(json!({
                "content": content,
                "count": count,
                "actors": logins
                    .into_iter()
                    .filter(|l| viewer.is_empty() || !l.eq_ignore_ascii_case(viewer))
                    .collect::<Vec<_>>(),
                "viewerHasReacted": !viewer.is_empty()
                    && group.get("viewerHasReacted") == Some(&Value::Bool(true)),
            }))
        })
        .collect()
}

/// Classifies changed files into `code`, `tests`, `mocks`, `generated`, and `docs` addition/deletion buckets.
#[must_use]
pub fn breakdown(stats: &Value) -> Value {
    if stats.get("truncated") == Some(&Value::Bool(true)) {
        return Value::Null;
    }
    let mut result = json!({
        "code": {"additions": 0, "deletions": 0},
        "tests": {"additions": 0, "deletions": 0},
        "mocks": {"additions": 0, "deletions": 0},
        "generated": {"additions": 0, "deletions": 0},
        "docs": {"additions": 0, "deletions": 0},
    });
    for file in array(stats.get("files")) {
        let kind = classify(text(file, "path"));
        for field in ["additions", "deletions"] {
            let count = result
                .get(kind)
                .and_then(|v| v.get(field))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if let Some(bucket) = result.get_mut(kind) {
                bucket[field] = json!(
                    count.saturating_add(file.get(field).and_then(Value::as_u64).unwrap_or(0))
                );
            }
        }
    }
    result
}

fn classify(path: &str) -> &'static str {
    let path = path.replace('\\', "/");
    let mut parts: Vec<&str> = path.split('/').collect();
    let name = parts.pop().unwrap_or("");
    let lower = name.to_lowercase();
    let dir = |names: &[&str]| {
        parts
            .iter()
            .any(|p| names.contains(&p.to_lowercase().as_str()))
    };
    let locks = [
        "bun.lock",
        "bun.lockb",
        "cargo.lock",
        "composer.lock",
        "deno.lock",
        "flake.lock",
        "gemfile.lock",
        "go.sum",
        "gradle.lockfile",
        "mix.lock",
        "npm-shrinkwrap.json",
        "package-lock.json",
        "packages.lock.json",
        "pipfile.lock",
        "pnpm-lock.yaml",
        "podfile.lock",
        "poetry.lock",
        "pubspec.lock",
        "uv.lock",
        "yarn.lock",
    ];
    if locks.contains(&lower.as_str())
        || name.contains(".generated.")
        || name.contains(".gen.")
        || [
            ".g.dart",
            ".pb.go",
            "_pb2.py",
            "_pb2_grpc.py",
            ".pb.cc",
            ".pb.h",
            ".min.js",
            ".min.css",
            ".js.map",
            ".css.map",
        ]
        .iter()
        .any(|s| name.ends_with(s))
        || dir(&["__generated__", "_generated", "generated"])
    {
        return "generated";
    }
    let stem = name.rsplit_once('.').map_or(name, |(s, _)| s);
    if name.ends_with(".snap")
        || [
            "mock", "mocks", "fixture", "fixtures", "stub", "stubs", "fake", "fakes",
        ]
        .iter()
        .any(|s| {
            stem.ends_with(&format!(".{s}"))
                || name.strip_prefix(s).is_some_and(|r| {
                    r.is_empty()
                        || r.starts_with(['-', '_', '.'])
                        || r.starts_with(char::is_uppercase)
                })
        })
        || dir(&[
            "__fixtures__",
            "__mocks__",
            "__snapshots__",
            "fakes",
            "fixture",
            "fixtures",
            "mock",
            "mocks",
            "stubs",
            "testdata",
        ])
    {
        return "mocks";
    }
    let test_stem = stem.to_lowercase();
    let class = [
        "java", "kt", "kts", "scala", "groovy", "cs", "php", "swift", "m",
    ]
    .contains(&name.rsplit('.').next().unwrap_or(""))
        && ["Test", "Tests", "Spec"].iter().any(|s| stem.ends_with(s));
    if [
        ".test", ".spec", ".e2e", ".eval", ".stories", "_test", "_spec",
    ]
    .iter()
    .any(|s| test_stem.ends_with(s))
        || (lower.starts_with("test_") && lower.ends_with(".py"))
        || lower == "conftest.py"
        || test_stem == "vitest.setup"
        || test_stem == "jest.setup"
        || class
        || dir(&[
            "__tests__",
            "__test__",
            "cypress",
            "e2e",
            "evals",
            "spec",
            "specs",
            "test",
            "tests",
        ])
    {
        return "tests";
    }
    if ["md", "mdx", "markdown", "rst", "adoc", "txt"]
        .contains(&lower.rsplit('.').next().unwrap_or(""))
        && !(lower.ends_with(".txt")
            && (lower.starts_with("requirements")
                || lower.starts_with("constraints")
                || ["cmakelists.txt", "robots.txt", "llms.txt"].contains(&lower.as_str())))
    {
        return "docs";
    }
    "code"
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{HeadChecks, MergeQueue, head_checks, merge_queue};
    use crate::wire::PullRequestCheckCounts;

    fn node(rollup: &Value) -> Value {
        json!({"headRefOid": "head", "commits": {"nodes": [
            {"commit": {"oid": "head", "statusCheckRollup": rollup}}
        ]}})
    }

    fn counted(state: &str, runs: &Value, statuses: &Value) -> Value {
        node(&json!({"state": state, "contexts": {
            "checkRunCountsByState": runs, "statusContextCountsByState": statuses
        }}))
    }

    const NONE: HeadChecks = HeadChecks::Known {
        state: None,
        counts: None,
    };

    #[test]
    fn head_checks_count_every_check_run_and_commit_status() {
        let raw = counted(
            "PENDING",
            &json!([
                {"state": "SUCCESS", "count": 3},
                {"state": "NEUTRAL", "count": 1},
                {"state": "SKIPPED", "count": 2},
                {"state": "FAILURE", "count": 1},
                {"state": "QUEUED", "count": 1},
                {"state": "IN_PROGRESS", "count": 2}
            ]),
            &json!([{"state": "SUCCESS", "count": 1}, {"state": "PENDING", "count": 1}]),
        );
        assert_eq!(
            head_checks(&raw, false),
            HeadChecks::Known {
                state: Some("pending".to_owned()),
                counts: Some(PullRequestCheckCounts {
                    passed: 7,
                    total: 12
                }),
            }
        );
    }

    #[test]
    fn merge_queue_tells_an_exit_from_missing_queue_data() {
        let node = |state: &str, queued: Value, entry: Value| json!({"state": state, "isInMergeQueue": queued, "mergeQueueEntry": entry});
        let entry = || json!({"position": 3});
        for (raw, withheld, expected) in [
            (
                node("OPEN", json!(true), entry()),
                false,
                MergeQueue::Queued(3),
            ),
            (
                node("OPEN", json!(false), Value::Null),
                false,
                MergeQueue::Out,
            ),
            // Nothing below proves that an open pull request left the queue.
            (
                node("OPEN", json!(false), Value::Null),
                true,
                MergeQueue::Missing,
            ),
            (
                node("OPEN", json!(true), Value::Null),
                false,
                MergeQueue::Missing,
            ),
            (
                node("OPEN", json!(true), json!({})),
                false,
                MergeQueue::Missing,
            ),
            (
                node("OPEN", json!(false), entry()),
                false,
                MergeQueue::Missing,
            ),
            (json!({"state": "OPEN"}), false, MergeQueue::Missing),
            // An ended pull request waits in no queue, whatever GitHub still says.
            (node("MERGED", json!(true), entry()), false, MergeQueue::Out),
            (json!({"state": "CLOSED"}), true, MergeQueue::Out),
        ] {
            assert_eq!(merge_queue(&raw, withheld), expected, "{raw} {withheld}");
        }
    }

    #[test]
    fn head_checks_tell_no_checks_from_missing_check_data() {
        assert_eq!(head_checks(&node(&Value::Null), false), NONE);
        assert_eq!(
            head_checks(&counted("PENDING", &json!([]), &json!([])), false),
            NONE
        );
        let mut other_commit = counted(
            "SUCCESS",
            &json!([{"state": "SUCCESS", "count": 1}]),
            &json!([]),
        );
        other_commit["headRefOid"] = json!("newer");
        for (raw, partial) in [
            (node(&Value::Null), true),
            (counted("SUCCESS", &Value::Null, &json!([])), false),
            (counted("SUCCESS", &json!([]), &Value::Null), false),
            (
                counted("SUCCESS", &json!([{"state": "SUCCESS"}]), &json!([])),
                false,
            ),
            (node(&json!({"state": "SUCCESS"})), false),
            (
                json!({"headRefOid": "head", "commits": {"nodes": [{"commit": {"oid": "head"}}]}}),
                false,
            ),
            (
                json!({"headRefOid": "head", "commits": {"nodes": [null]}}),
                true,
            ),
            (other_commit, false),
        ] {
            assert_eq!(head_checks(&raw, partial), HeadChecks::Missing, "{raw}");
        }
    }
}
