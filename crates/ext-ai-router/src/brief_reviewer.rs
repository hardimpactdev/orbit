//! Read-only brief review inference on the Gateway.
//!
//! The tasks extension reviews a requested Backlog start's brief before any task instance exists. It asks a
//! [`BriefReviewer`] for one completion over the immutable brief snapshot alone. The request names no tools and grants
//! no write capability: the model can only answer text, and the caller validates that text as a verdict.
//!
//! [`RouterBriefReviewer`] sends that request through the configured `CLIProxyAPI` with the Gateway's client key, after
//! checking that the role selection's provider instance maps to a provider family the router serves and that the
//! router offers the model for it. A selection it cannot serve is [`BriefReviewFailure::Unsupported`] and makes no
//! model call.

use std::time::Duration;

use futures::future::BoxFuture;
use laravel::crypt::Encrypted;
use orbit_extension::Host;
use serde_json::{Value, json};

use crate::snapshot::{self, Provider, Snapshot};

/// What the reviewer reads: the role selection and the brief snapshot. Nothing else reaches the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BriefReviewRequest {
    /// The reviewer role's provider instance, such as `claudeAgent` or `codex`.
    pub provider: String,
    /// The reviewer role's model.
    pub model: String,
    /// The reviewer role's neutral effort, or none for the model's default.
    pub effort: Option<String>,
    /// The immutable brief version snapshot, as stored JSON.
    pub snapshot: String,
}

/// Why a review produced no answer. None of these is a verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BriefReviewFailure {
    /// The selection cannot run here: no model call was made.
    Unsupported(String),
    /// The model did not answer in time.
    Timeout,
    /// The model call failed or answered no text.
    Failed(String),
}

impl BriefReviewFailure {
    /// The stored code of the failure.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Unsupported(_) => "unsupported_selection",
            Self::Timeout => "timeout",
            Self::Failed(_) => "model_failed",
        }
    }

    /// A message without secrets.
    pub fn message(&self) -> String {
        match self {
            Self::Unsupported(m) | Self::Failed(m) => m.clone(),
            Self::Timeout => "The brief reviewer model did not answer in time.".to_owned(),
        }
    }
}

/// Answers the model's raw text for one read-only brief review.
pub trait BriefReviewer: Send + Sync + 'static {
    /// Runs one review. The answer is the model's text, unvalidated.
    fn review<'a>(
        &'a self,
        host: &'a dyn Host,
        request: &'a BriefReviewRequest,
    ) -> BoxFuture<'a, Result<String, BriefReviewFailure>>;
}

/// What the reviewer is told. The verdict format is the tasks extension's brief-review contract.
pub(crate) const INSTRUCTIONS: &str = "You review an Orbit task brief before any work starts. You cannot run tools, read \
files or change anything. Read the brief snapshot the user sends and decide whether an implementer can start from it \
as written: a clear problem, an expected outcome, guardrails, and deliverables that prove the outcome. Answer with one \
JSON object and nothing else: {\"verdict\": \"approved\"} when it is ready, or {\"verdict\": \"changes_requested\", \
\"findings\": \"<what must change>\"} when it is not.";

const TIMEOUT: Duration = Duration::from_secs(300);
const RESPONSE_LIMIT: usize = 1024 * 1024;

/// The production reviewer: one chat completion through `CLIProxyAPI`.
#[derive(Debug)]
pub struct RouterBriefReviewer {
    http: Result<reqwest::Client, reqwest::Error>,
    timeout: Duration,
}

impl Default for RouterBriefReviewer {
    fn default() -> Self {
        orbit_http::ensure_crypto_provider();
        Self {
            http: orbit_http::hardened_client(Duration::from_secs(5), TIMEOUT).build(),
            timeout: TIMEOUT,
        }
    }
}

impl BriefReviewer for RouterBriefReviewer {
    fn review<'a>(
        &'a self,
        host: &'a dyn Host,
        request: &'a BriefReviewRequest,
    ) -> BoxFuture<'a, Result<String, BriefReviewFailure>> {
        Box::pin(async move {
            let unavailable = |m: &str| BriefReviewFailure::Unsupported(m.to_owned());
            if !host.extension_enabled(crate::SLUG).await.unwrap_or(false) {
                return Err(unavailable("AI Router is disabled."));
            }
            let snapshot = snapshot::read(host)
                .await
                .map_err(|_| unavailable("The AI Router model list could not be read."))?
                .ok_or_else(|| unavailable("The AI Router has not listed its models yet."))?;
            compatible(&snapshot, &request.provider, &request.model)?;
            let row = host
                .database()
                .map_err(|_| unavailable("The AI Router setup could not be read."))?
                .query("SELECT router_url, client_key FROM ai_router_setups WHERE id = 1")
                .select_one()
                .await
                .map_err(|_| unavailable("The AI Router setup could not be read."))?
                .ok_or_else(|| unavailable("The AI Router has not been set up."))?;
            let base: String = row
                .try_get(0)
                .map_err(|_| unavailable("The AI Router setup could not be read."))?;
            let key: Option<Encrypted<String>> = row
                .try_get(1)
                .map_err(|_| unavailable("The AI Router setup could not be read."))?;
            let key = key
                .ok_or_else(|| unavailable("Configure a CLIProxyAPI client key to serve models."))?
                .into_inner();
            let http = self
                .http
                .as_ref()
                .map_err(|_| BriefReviewFailure::Failed("No HTTP client.".into()))?;
            let call = async {
                let response = http
                    .post(format!("{base}/v1/chat/completions"))
                    .bearer_auth(key)
                    .json(&body(request))
                    .send()
                    .await
                    .map_err(|_| failed())?;
                if !response.status().is_success() {
                    return Err(BriefReviewFailure::Failed(format!(
                        "CLIProxyAPI answered {}.",
                        response.status().as_u16()
                    )));
                }
                let answer: Value = orbit_http::read_bounded_json(response, RESPONSE_LIMIT)
                    .await
                    .map_err(|_| failed())?;
                completion_text(&answer)
            };
            tokio::time::timeout(self.timeout, call)
                .await
                .map_err(|_| BriefReviewFailure::Timeout)?
        })
    }
}

fn failed() -> BriefReviewFailure {
    BriefReviewFailure::Failed("CLIProxyAPI could not serve the brief review.".into())
}

/// The router provider family a role's provider instance runs on, or none when it has no read-only route here.
fn family(provider: &str) -> Option<Provider> {
    match provider {
        "claudeAgent" => Some(Provider::Claude),
        "codex" => Some(Provider::Codex),
        "grok" => Some(Provider::Grok),
        "antigravity" => Some(Provider::Antigravity),
        _ => None,
    }
}

/// Refuses a selection the router cannot serve: an unknown provider instance, or a model its family does not offer.
fn compatible(snapshot: &Snapshot, provider: &str, model: &str) -> Result<(), BriefReviewFailure> {
    let family = family(provider).ok_or_else(|| {
        BriefReviewFailure::Unsupported(format!(
            "Provider instance {provider} has no read-only brief review route."
        ))
    })?;
    if snapshot
        .offered
        .get(&family)
        .is_some_and(|models| models.contains(model))
    {
        Ok(())
    } else {
        Err(BriefReviewFailure::Unsupported(format!(
            "The AI Router does not offer model {model} for {}.",
            family.as_str()
        )))
    }
}

/// The completion request: the instructions and the snapshot, no tools, no tool choice, no stream.
fn body(request: &BriefReviewRequest) -> Value {
    let mut body = json!({
        "model": request.model,
        "stream": false,
        "messages": [
            {"role": "system", "content": INSTRUCTIONS},
            {"role": "user", "content": request.snapshot},
        ],
    });
    if let Some(effort) = &request.effort {
        body["reasoning_effort"] = json!(effort);
    }
    body
}

/// The first choice's text, or a failure for an answer without one.
fn completion_text(answer: &Value) -> Result<String, BriefReviewFailure> {
    answer["choices"][0]["message"]["content"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| BriefReviewFailure::Failed("The model answered no text.".into()))
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use chrono::Utc;

    use super::*;

    fn request() -> BriefReviewRequest {
        BriefReviewRequest {
            provider: "claudeAgent".into(),
            model: "claude-opus-5-5".into(),
            effort: Some("high".into()),
            snapshot: r#"{"title":"t","brief":"b","deliverables":[],"subtasks":[]}"#.into(),
        }
    }

    #[test]
    fn brief_review_request_sends_only_the_snapshot_and_no_tools() {
        let body = body(&request());
        let keys: BTreeSet<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            BTreeSet::from(["model", "stream", "messages", "reasoning_effort"])
        );
        assert_eq!(body["messages"].as_array().unwrap().len(), 2);
        assert_eq!(body["messages"][1]["content"], request().snapshot);
        assert_eq!(body["messages"][0]["content"], INSTRUCTIONS);
        let without = super::body(&BriefReviewRequest {
            effort: None,
            ..request()
        });
        assert!(without.get("reasoning_effort").is_none());
    }

    #[test]
    fn brief_review_compatibility_needs_a_known_provider_and_an_offered_model() {
        let snapshot = Snapshot::new(
            Utc::now(),
            vec![],
            vec![],
            BTreeMap::from([(
                Provider::Claude,
                BTreeSet::from(["claude-opus-5-5".to_owned()]),
            )]),
        );
        assert_eq!(
            compatible(&snapshot, "claudeAgent", "claude-opus-5-5"),
            Ok(())
        );
        for (provider, model) in [
            ("claudeAgent", "claude-unknown"),
            ("codex", "claude-opus-5-5"),
            ("custom", "claude-opus-5-5"),
        ] {
            let refused = compatible(&snapshot, provider, model).unwrap_err();
            assert_eq!(
                refused.code(),
                "unsupported_selection",
                "{provider} {model}"
            );
        }
    }

    #[test]
    fn brief_review_completion_text_needs_a_non_empty_answer() {
        let answer = json!({"choices": [{"message": {"content": "{\"verdict\":\"approved\"}"}}]});
        assert_eq!(
            completion_text(&answer).unwrap(),
            "{\"verdict\":\"approved\"}"
        );
        for answer in [
            json!({}),
            json!({"choices": []}),
            json!({"choices": [{"message": {"content": "  "}}]}),
            json!({"choices": [{"message": {"tool_calls": []}}]}),
        ] {
            assert_eq!(completion_text(&answer).unwrap_err().code(), "model_failed");
        }
        assert_eq!(BriefReviewFailure::Timeout.code(), "timeout");
    }
}
