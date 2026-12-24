//! Webhook hints for Actions observation (`ci.actions_observe` step 1.5, chart `docs/flows/ci/actions-observe.mmd`).
//!
//! A signed `check_run`, `check_suite` or `push` delivery that the receiver handled asks the observer to re-read the
//! head commit it names. The hint is never a fact: the observer reads GitHub over REST, and nothing from the body is
//! kept beyond the repository ID and head SHA it holds in memory until that read. The hint runs after the delivery's
//! own reactions and its record, never changes the reply, and cannot fail, wait or retry the delivery.

use serde_json::Value;

use crate::github::actions::observe::ActionsObserver;
use crate::github::checks::valid_sha;

/// The events that hint: each names the commit its checks run on.
const EVENTS: [&str; 3] = ["check_run", "check_suite", "push"];

/// Conclusions that mean a single `check_run` finished without a failure; `check_suite` covers green suites.
const GREEN_CONCLUSIONS: [&str; 3] = ["success", "neutral", "skipped"];

/// The repository ID and head SHA a delivery hints, when it is a hinting event that names both.
///
/// Only events that mark a suite lifecycle boundary or a failure hint:
/// - `push`: non-deleted pushes hint `after`
/// - `check_suite`: `requested` and `completed`
/// - `check_run`: `completed` with a non-green conclusion (green jobs are covered by `check_suite`, and
///   `created`/`in_progress` floods would otherwise exhaust the GitHub App installation's REST quota)
fn target(event: &str, body: &[u8]) -> Option<(i64, String)> {
    if !EVENTS.contains(&event) {
        return None;
    }
    let body: Value = serde_json::from_slice(body).ok()?;
    let repository_id = body["repository"]["id"].as_i64()?;
    let head = match event {
        "check_run" => {
            if body["action"].as_str() != Some("completed") {
                return None;
            }
            if body["check_run"]["conclusion"]
                .as_str()
                .is_some_and(|c| GREEN_CONCLUSIONS.contains(&c))
            {
                return None;
            }
            &body["check_run"]["head_sha"]
        }
        "check_suite" => {
            if !matches!(body["action"].as_str(), Some("requested" | "completed")) {
                return None;
            }
            &body["check_suite"]["head_sha"]
        }
        _ if body["deleted"] == true => return None,
        _ => &body["after"],
    }
    .as_str()?;
    (valid_sha(head) && head.bytes().any(|b| b != b'0')).then(|| (repository_id, head.to_owned()))
}

/// Asks `observer` to refresh the head the delivery names. Never blocks; the observer ignores a repository that is
/// not a source.
pub(super) fn hint(observer: &ActionsObserver, event: &str, body: &[u8]) {
    if let Some((repository_id, head)) = target(event, body) {
        observer.refresh(repository_id, Some(&head));
    }
}

/// [`hint`] to the Hub's observer. Without one, the hint is dropped and logged; reconciliation covers it.
pub(super) async fn send(event: &str, body: &[u8]) {
    if target(event, body).is_none() {
        return;
    }
    match laravel::container::resolve::<ActionsObserver>().await {
        Ok(observer) => hint(&observer, event, body),
        Err(error) => {
            tracing::warn!(%error, event, "Actions observation hint dropped: no observer")
        }
    }
}

#[cfg(test)]
#[path = "actions_hints_tests.rs"]
mod tests;
