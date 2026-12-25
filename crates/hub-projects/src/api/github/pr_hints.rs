//! Non-blocking post-record webhook hints for the Hub pull request observer (`pull_request.observe`,
//! chart `docs/flows/pull-request/observe.mmd`), plus immediate uninstall/removal purge.

use serde_json::Value;

use crate::db::github as gdb;
use crate::github::checks::valid_sha;
use crate::github::pull_requests::observe::PrObserver;

/// Sends a non-blocking hint to `PrObserver` after a verified webhook delivery is handled & recorded.
pub(super) async fn send(event: &str, body: &[u8]) {
    let Ok(observer) = laravel::container::resolve::<PrObserver>().await else {
        return;
    };
    hint(&observer, event, body);
}

/// Immediately fences & purges PR projections for installations removed or suspended during an
/// installation webhook (called BEFORE replying 200 to GitHub).
pub(super) async fn purge_after_installation_sync() {
    let Ok(observer) = laravel::container::resolve::<PrObserver>().await else {
        return;
    };
    let active_ids: Vec<i64> = match gdb::app().await {
        Ok(Some(app)) => app
            .installations
            .unwrap_or_default()
            .into_iter()
            .filter(|i| !i.suspended)
            .map(|i| i.id)
            .collect(),
        _ => Vec::new(),
    };
    if let Err(err) = observer.purge_inactive_installations(&active_ids).await {
        tracing::warn!(error = %err, "could not purge inactive PR projections after installation event");
    }
}

pub(super) fn hint(observer: &PrObserver, event: &str, body: &[u8]) {
    let Ok(payload) = serde_json::from_slice::<Value>(body) else {
        return;
    };
    let Some(repo_id) = payload.pointer("/repository/id").and_then(Value::as_i64) else {
        return;
    };
    let repository = payload
        .pointer("/repository/full_name")
        .and_then(Value::as_str)
        .unwrap_or_default();

    match event {
        "pull_request"
        | "pull_request_review"
        | "pull_request_review_comment"
        | "pull_request_review_thread" => {
            if let Some(number) = payload
                .pointer("/pull_request/number")
                .or_else(|| payload.pointer("/thread/pull_request/number"))
                .and_then(Value::as_i64)
                .filter(|n| *n >= 1)
            {
                observer.hint_pr(repo_id, repository, number);
            }
        }
        "issue_comment" => {
            if payload
                .pointer("/issue/pull_request")
                .is_some_and(|v| !v.is_null())
                && let Some(number) = payload
                    .pointer("/issue/number")
                    .and_then(Value::as_i64)
                    .filter(|n| *n >= 1)
            {
                observer.hint_pr(repo_id, repository, number);
            }
        }
        "check_run" | "check_suite" => {
            let action = payload.get("action").and_then(Value::as_str);
            if event == "check_run" {
                // A green check moves the counts too, so every completed one counts.
                if action != Some("completed") {
                    return;
                }
            } else if !matches!(action, Some("requested" | "completed")) {
                return;
            }
            let root = if event == "check_run" {
                "/check_run"
            } else {
                "/check_suite"
            };
            let mut matched = false;
            if let Some(prs) = payload
                .pointer(&format!("{root}/pull_requests"))
                .and_then(Value::as_array)
            {
                for pr in prs {
                    if let Some(number) =
                        pr.get("number").and_then(Value::as_i64).filter(|n| *n >= 1)
                    {
                        observer.hint_pr(repo_id, repository, number);
                        matched = true;
                    }
                }
            }
            if !matched
                && let Some(sha) = payload
                    .pointer(&format!("{root}/head_sha"))
                    .and_then(Value::as_str)
                    .filter(|s| valid_sha(s))
            {
                observer.hint_head(repo_id, sha);
            }
        }
        "status" => {
            if let Some(sha) = payload
                .get("sha")
                .and_then(Value::as_str)
                .filter(|s| valid_sha(s))
            {
                observer.hint_head(repo_id, sha);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::hint;
    use crate::github::pull_requests::observe::PrObserver;

    #[test]
    fn every_completed_check_run_hints_its_pull_request_whatever_its_result() {
        for (action, conclusion, expected) in [
            ("completed", json!("success"), vec![(5, 7)]),
            ("completed", json!("neutral"), vec![(5, 7)]),
            ("completed", json!("skipped"), vec![(5, 7)]),
            ("completed", json!("failure"), vec![(5, 7)]),
            ("created", json!(null), vec![]),
        ] {
            let observer = PrObserver::default();
            let body = json!({
                "action": action, "repository": {"id": 5, "full_name": "acme/shop"},
                "check_run": {"conclusion": conclusion, "pull_requests": [{"number": 7}]}
            });
            hint(&observer, "check_run", body.to_string().as_bytes());
            assert_eq!(observer.hinted_prs(), expected, "{action} {conclusion}");
        }
    }
}
