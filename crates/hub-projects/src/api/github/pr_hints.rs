//! Non-blocking post-record webhook hints for the Hub pull request observer (`pull_request.observe`,
//! chart `docs/flows/pull-request/observe.mmd`), plus immediate uninstall/removal purge.

use serde_json::Value;

use crate::db::{github as gdb, pull_requests::Change};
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

pub(crate) fn hint(observer: &PrObserver, event: &str, body: &[u8]) {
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

    let action = payload.get("action").and_then(Value::as_str);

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
                let retargeted =
                    action == Some("edited") && payload.pointer("/changes/base").is_some();
                let change = if event == "pull_request"
                    && (retargeted || matches!(action, Some("opened" | "reopened" | "synchronize")))
                {
                    Change::Revision
                } else {
                    Change::Discussion
                };
                observer.hint_pr(repo_id, repository, number, change);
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
                observer.hint_pr(repo_id, repository, number, Change::Discussion);
            }
        }
        // The head that a push moved away from still finds its pull requests. A deleted branch closes them, which has an
        // event of its own.
        "push" => {
            if payload.get("deleted") != Some(&Value::Bool(true))
                && let Some(before) = payload
                    .get("before")
                    .and_then(Value::as_str)
                    .filter(|sha| valid_sha(sha) && sha.bytes().any(|b| b != b'0'))
            {
                observer.hint_head(repo_id, before, Change::Revision);
            }
        }
        "check_run" | "check_suite" => {
            // Every start and every end moves the checks, whatever the result.
            let started = if event == "check_run" {
                "created"
            } else {
                "requested"
            };
            if !action.is_some_and(|action| {
                action == started || matches!(action, "rerequested" | "completed")
            }) {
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
                        observer.hint_pr(repo_id, repository, number, Change::Checks);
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
                observer.hint_head(repo_id, sha, Change::Checks);
            }
        }
        "status" => {
            if let Some(sha) = payload
                .get("sha")
                .and_then(Value::as_str)
                .filter(|s| valid_sha(s))
            {
                observer.hint_head(repo_id, sha, Change::Checks);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::hint;
    use crate::db::pull_requests::Change::{self, Checks, Discussion, Revision};
    use crate::github::pull_requests::observe::PrObserver;

    const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    type PullRequest = (i64, i64, Change);
    type Head = (i64, String, Change);

    /// The pull requests and head commits that one delivery from repository 5 hints.
    fn hinted(event: &str, mut body: Value) -> (Vec<PullRequest>, Vec<Head>) {
        let observer = PrObserver::default();
        body["repository"] = json!({"id": 5, "full_name": "acme/shop"});
        hint(&observer, event, body.to_string().as_bytes());
        (observer.hinted_prs(), observer.hinted_heads())
    }

    #[test]
    fn a_delivery_hints_its_pull_request_with_what_it_can_change() {
        let pull = |action: &str| json!({"action": action, "pull_request": {"number": 7}});
        let run = |action: &str, conclusion: Value| json!({"action": action, "check_run": {"conclusion": conclusion, "pull_requests": [{"number": 7}]}});
        let suite = |action: &str| json!({"action": action, "check_suite": {"pull_requests": [{"number": 7}]}});
        let comment =
            json!({"action": "edited", "issue": {"number": 7, "pull_request": {"url": "u"}}});
        let mut retargeted = pull("edited");
        retargeted["changes"] = json!({"base": {"ref": {"from": "main"}}});
        let mut retitled = pull("edited");
        retitled["changes"] = json!({"title": {"from": "Old"}});
        for (event, body, expected) in [
            ("pull_request", pull("synchronize"), Some(Revision)),
            ("pull_request", pull("reopened"), Some(Revision)),
            ("pull_request", retargeted, Some(Revision)),
            ("pull_request", retitled, Some(Discussion)),
            ("pull_request", pull("labeled"), Some(Discussion)),
            ("pull_request", pull("closed"), Some(Discussion)),
            ("pull_request_review", pull("submitted"), Some(Discussion)),
            (
                "pull_request_review_comment",
                pull("edited"),
                Some(Discussion),
            ),
            (
                "pull_request_review_thread",
                pull("resolved"),
                Some(Discussion),
            ),
            ("issue_comment", comment, Some(Discussion)),
            ("check_run", run("created", json!(null)), Some(Checks)),
            (
                "check_run",
                run("rerequested", json!("failure")),
                Some(Checks),
            ),
            (
                "check_run",
                run("completed", json!("success")),
                Some(Checks),
            ),
            (
                "check_run",
                run("completed", json!("skipped")),
                Some(Checks),
            ),
            (
                "check_run",
                run("completed", json!("failure")),
                Some(Checks),
            ),
            ("check_run", run("requested_action", json!(null)), None),
            ("check_suite", suite("requested"), Some(Checks)),
            ("check_suite", suite("completed"), Some(Checks)),
            // A plain issue, and an event about no pull request.
            (
                "issue_comment",
                json!({"action": "created", "issue": {"number": 7}}),
                None,
            ),
            ("release", json!({"action": "published"}), None),
        ] {
            let expected: Vec<_> = expected.map(|change| (5, 7, change)).into_iter().collect();
            assert_eq!(
                hinted(event, body.clone()),
                (expected, vec![]),
                "{event} {body}"
            );
        }
    }

    #[test]
    fn a_delivery_without_a_pull_request_hints_the_head_it_names() {
        let zeros = "0".repeat(40);
        for (event, body, expected) in [
            ("status", json!({"sha": SHA}), Some(Checks)),
            (
                "check_run",
                json!({"action": "created", "check_run": {"head_sha": SHA, "pull_requests": []}}),
                Some(Checks),
            ),
            (
                "push",
                json!({"before": SHA, "deleted": false}),
                Some(Revision),
            ),
            // A new branch had no head before, and a deleted one has none after.
            ("push", json!({"before": zeros, "deleted": false}), None),
            ("push", json!({"before": SHA, "deleted": true}), None),
        ] {
            let expected: Vec<_> = expected
                .map(|change| (5, SHA.to_owned(), change))
                .into_iter()
                .collect();
            assert_eq!(
                hinted(event, body.clone()),
                (vec![], expected),
                "{event} {body}"
            );
        }
    }
}
