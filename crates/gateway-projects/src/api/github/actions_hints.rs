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

/// The repository ID and head SHA a delivery hints, when it is a hinting event that names both. A push that deletes
/// its ref names no head.
fn target(event: &str, body: &[u8]) -> Option<(i64, String)> {
    if !EVENTS.contains(&event) {
        return None;
    }
    let body: Value = serde_json::from_slice(body).ok()?;
    let repository_id = body["repository"]["id"].as_i64()?;
    let head = match event {
        "check_run" => &body["check_run"]["head_sha"],
        "check_suite" => &body["check_suite"]["head_sha"],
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
