//! A pull request watch's wake and how several become one, as upstream's
//! `apps/server/src/orchestration-v2/pullRequestWatch.ts` does it
//! (`combinePullRequestWatchWakes`). The engine rebuilds a queued wake with it; what a wake
//! says is written in `conn-source-control` (`pull_requests/watch.rs`).

use serde_json::{Value, json};

/// The closing of a wake for one pull request that is still watched. [`combine`] finds a
/// wake's closing by this exact text.
pub const WATCHING_CLOSING: &str = "Look into each item and act on it as your task requires. This PR stays linked and watched, so do not link, watch, or list it again. End your turn when you are done, and Conn wakes you on the next change. When you hand the work back to the user, call unwatch_pull_request first so the thread returns to their inbox.";
const WATCHING_CLOSING_PLURAL: &str = "Look into each item and act on it as your task requires. Each PR Conn still watches stays linked and watched, so do not link, watch, or list them again. End your turn when you are done, and Conn wakes you on the next change. When you hand the work back to the user, call unwatch_pull_request for each first so the thread returns to their inbox.";

/// `PullRequestWatchWake`: the text and the notification (`{source, outcome, summary}`).
#[derive(Clone, Debug, PartialEq)]
pub struct Wake {
    pub text: String,
    pub outcome: &'static str,
    pub summary: String,
}

impl Wake {
    pub fn notification(&self) -> Value {
        json!({"source": {"kind": "monitor"}, "outcome": self.outcome, "summary": self.summary})
    }
}

/// Render the same section at observation time and after filtering obsolete changes.
pub fn render(number: u64, header: &str, footer: &str, exhausted: bool, changes: &[Value]) -> Wake {
    let mut text = header.to_owned();
    let mut summary = Vec::new();
    for change in changes {
        text.push('\n');
        text.push_str(change["text"].as_str().unwrap_or_default());
        summary.push(change["summary"].as_str().unwrap_or_default());
    }
    text.push_str("\n\n");
    text.push_str(footer);
    if exhausted {
        summary.push("stopped watching");
    }
    let outcome = if changes.iter().any(|c| c["outcome"] == "failed") {
        "failed"
    } else if changes.iter().all(|c| c["outcome"] == "completed") {
        "completed"
    } else {
        "updated"
    };
    Wake {
        text,
        summary: format!("#{number}: {}", summary.join(", ")),
        outcome,
    }
}

/// The flat fields summarize the surviving items for readers of earlier stamps.
pub fn set_changes(fields: &mut serde_json::Map<String, Value>, changes: Vec<Value>) {
    fields.insert(
        "changeKinds".into(),
        Value::Array(changes.iter().map(|c| c["kind"].clone()).collect()),
    );
    for key in ["failedChecks", "mergeQueueRemovalId"] {
        fields.remove(key);
        if let Some(value) = changes.iter().find_map(|c| c.get(key)) {
            fields.insert(key.into(), value.clone());
        }
    }
    fields.insert("changes".into(), Value::Array(changes));
}

/// `combinePullRequestWatchWakes`: one wake for several pull requests, closing said once.
pub fn combine(wakes: &[Wake]) -> Option<Wake> {
    match wakes {
        [] => None,
        [one] => Some(one.clone()),
        _ => {
            let closing = format!("\n\n{WATCHING_CLOSING}");
            let watching = wakes.iter().any(|w| w.text.ends_with(&closing));
            let mut texts: Vec<&str> = wakes
                .iter()
                .map(|w| w.text.strip_suffix(closing.as_str()).unwrap_or(&w.text))
                .collect();
            if watching {
                texts.push(WATCHING_CLOSING_PLURAL);
            }
            let outcome = if wakes.iter().any(|w| w.outcome == "failed") {
                "failed"
            } else if wakes.iter().all(|w| w.outcome == "completed") {
                "completed"
            } else {
                "updated"
            };
            Some(Wake {
                text: texts.join("\n\n"),
                outcome,
                summary: wakes
                    .iter()
                    .map(|w| w.summary.as_str())
                    .collect::<Vec<_>>()
                    .join("; "),
            })
        }
    }
}
