//! `POST /api/orbit/message`: one short real message from a provider's CLI on this machine, which the Orbit rollout
//! asks for before other machines get the same versions. It starts no thread.
//!
//! The answer has to prove the machine's managed CLI on its way through the AI Router. So a provider that is off, runs an
//! executable or launch arguments of its own, or sends inference anywhere else is refused before anything is sent.
use std::{sync::Arc, time::Duration};

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use conn_contract::from_json;
use conn_provider::{Provider, ProviderError, TextGenerationRequest};
use conn_provider_support::endpoint::origin;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;

/// How long the CLI may take to start and answer. The Agent waits a little longer.
const TIMEOUT: Duration = Duration::from_secs(120);
const PROMPT: &str = "This is a connection check. Reply with exactly this JSON object and nothing else: {\"reply\":\"OK\"}";
const OUTPUT_SCHEMA: &str = r#"{"type":"object","properties":{"reply":{"type":"string"}},"required":["reply"],"additionalProperties":false}"#;
/// The longest reason passed on, in UTF-16 units.
const MAX_REASON: usize = 300;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Message {
    environment_id: String,
    /// The provider's driver, such as `codex`.
    driver: String,
    /// The exact model ID, never a family name.
    model: String,
    /// The AI Router's URL, as the Hub reaches it.
    router: String,
}

/// Why a message has no answer.
#[derive(Debug, PartialEq, Eq)]
enum Unanswered {
    /// Nothing was sent: this server cannot send the message the rollout needs.
    Unsent(String),
    /// The CLI was asked, and it, the AI Router or the model gave no answer.
    Failed(String),
}

/// The CLI's working folder: empty, so no project's settings or files take part.
struct Folder(std::path::PathBuf);

impl Folder {
    async fn new() -> std::io::Result<Self> {
        tokio::task::spawn_blocking(|| {
            let dir =
                std::env::temp_dir().join(format!("conn-message-{}", conn_support::uuid_v4()));
            std::fs::create_dir(&dir).map(|()| Self(dir))
        })
        .await
        .map_err(std::io::Error::other)?
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let dir = std::mem::take(&mut self.0);
        tokio::task::spawn_blocking(move || std::fs::remove_dir_all(dir));
    }
}

/// Answers `{"answered": true}`, or `{"answered": false, "sent", "reason"}`.
pub(super) async fn send(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<Message>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, Response> {
    let Json(message) = body.map_err(|_| StatusCode::BAD_REQUEST.into_response())?;
    super::delivery::authorize_agent(&state, &headers, &message.environment_id).await?;
    let answer = ask(&state.deps.providers.snapshot(), &message).await;
    let (sent, reason) = match answer {
        Ok(()) => return Ok(Json(json!({"answered": true}))),
        Err(Unanswered::Unsent(reason)) => (false, reason),
        Err(Unanswered::Failed(reason)) => (true, reason),
    };
    Ok(Json(json!({
        "answered": false,
        "sent": sent,
        "reason": conn_provider_support::redact::bounded(&reason, MAX_REASON),
    })))
}

async fn ask(providers: &[Arc<dyn Provider>], message: &Message) -> Result<(), Unanswered> {
    let driver = &message.driver;
    let unsent = |why: String| Unanswered::Unsent(why);
    // The machine's standard instance has the driver's own name. Another one may use another account or path.
    let provider = providers
        .iter()
        .find(|p| p.driver() == driver && p.instance_id().as_str() == driver)
        .ok_or_else(|| unsent(format!("There is no {driver} provider.")))?;
    let off = provider
        .server_provider_entry("")
        .is_some_and(|entry| entry["enabled"] == false);
    if off {
        return Err(unsent(format!("The {driver} provider is turned off.")));
    }
    let router = origin(&message.router)
        .ok_or_else(|| unsent("The AI Router's URL cannot be read.".into()))?;
    let route = provider.text_route().await;
    if let Some(why) = route.own_setup {
        return Err(unsent(format!("The {driver} provider {why}.")));
    }
    if route.endpoint.as_ref() != Some(&router) {
        return Err(unsent(format!(
            "The {driver} provider does not use the AI Router at {router}."
        )));
    }
    let model_selection = from_json(json!({"instanceId": driver, "model": message.model}))
        .map_err(|_| unsent("The model is not valid.".into()))?;
    let folder = Folder::new().await.map_err(|e| unsent(e.to_string()))?;
    let request = TextGenerationRequest {
        operation: "rolloutMessage".into(),
        cwd: folder.0.to_string_lossy().into_owned(),
        project_cwd: None,
        prompt: PROMPT.into(),
        output_schema: OUTPUT_SCHEMA.into(),
        model_selection,
        image_paths: Vec::new(),
        timeout: Some(TIMEOUT),
        investigate: false,
    };
    // A CLI can also hang outside its own limit, such as in its start check. Dropping the request stops it.
    let answer = tokio::time::timeout(TIMEOUT, provider.generate_text(request))
        .await
        .map_err(|_| Unanswered::Failed("The CLI did not answer in time.".into()))?;
    match answer {
        Ok(value)
            if value["reply"]
                .as_str()
                .is_some_and(|r| !r.trim().is_empty()) =>
        {
            Ok(())
        }
        Ok(_) => Err(Unanswered::Failed(
            "The CLI answered without a reply.".into(),
        )),
        Err(ProviderError::Unsupported { .. }) => Err(unsent(format!(
            "The {driver} provider cannot send a message."
        ))),
        Err(ProviderError::Failed { detail, .. }) => Err(Unanswered::Failed(detail)),
        Err(error) => Err(Unanswered::Failed(error.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use conn_provider::{BoxFuture, OpenSessionInput, OpenedSession, ProviderResult, TextRoute};

    use super::*;

    const ROUTER: &str = "http://router.test:8317";

    struct Cli {
        id: conn_contract::ProviderInstanceId,
        enabled: bool,
        route: TextRoute,
        answer: ProviderResult<Value>,
        asked: Mutex<Vec<TextGenerationRequest>>,
    }

    impl Provider for Cli {
        fn instance_id(&self) -> &conn_contract::ProviderInstanceId {
            &self.id
        }
        fn driver(&self) -> &str {
            "codex"
        }
        fn capabilities(
            &self,
        ) -> BoxFuture<'_, ProviderResult<conn_contract::ProviderCapabilities>> {
            unreachable!("a message opens no session")
        }
        fn open_session(
            &self,
            _: OpenSessionInput,
        ) -> BoxFuture<'_, ProviderResult<OpenedSession>> {
            unreachable!("a message opens no session")
        }
        fn server_provider_entry(&self, _: &str) -> Option<Value> {
            Some(json!({"enabled": self.enabled}))
        }
        fn text_route(&self) -> BoxFuture<'_, TextRoute> {
            Box::pin(async { self.route.clone() })
        }
        fn generate_text(
            &self,
            request: TextGenerationRequest,
        ) -> BoxFuture<'_, ProviderResult<Value>> {
            assert!(std::path::Path::new(&request.cwd).is_dir());
            self.asked.lock().unwrap().push(request);
            let answer = self.answer.clone();
            Box::pin(async move { answer })
        }
    }

    fn cli(id: &str, answer: ProviderResult<Value>) -> Cli {
        Cli {
            id: from_json(json!(id)).unwrap(),
            enabled: true,
            route: TextRoute {
                own_setup: None,
                endpoint: Some(ROUTER.into()),
            },
            answer,
            asked: Mutex::default(),
        }
    }

    fn message(driver: &str) -> Message {
        serde_json::from_value(json!({
            "environmentId": "e", "driver": driver, "model": "gpt-9-sol", "router": "http://Router.test:8317/v1",
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn a_message_runs_the_exact_model_on_the_standard_instance() {
        let other = Arc::new(cli("work", Ok(json!({"reply": "OK"}))));
        let codex = Arc::new(cli("codex", Ok(json!({"reply": "OK"}))));
        let providers: Vec<Arc<dyn Provider>> = vec![other.clone(), codex.clone()];
        ask(&providers, &message("codex")).await.unwrap();
        assert!(other.asked.lock().unwrap().is_empty());
        let asked = codex.asked.lock().unwrap().clone();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].model_selection.model, json!("gpt-9-sol"));
        assert!(!asked[0].investigate);
    }

    /// An answer over another executable or endpoint would prove nothing about the versions, so none is asked for.
    #[tokio::test]
    async fn a_provider_off_the_managed_router_path_sends_nothing() {
        let ok = || Ok(json!({"reply": "OK"}));
        let route = |own_setup, endpoint: Option<&str>| Cli {
            route: TextRoute {
                own_setup,
                endpoint: endpoint.map(str::to_owned),
            },
            ..cli("codex", ok())
        };
        for (provider, reason) in [
            (
                route(Some("uses its own executable"), Some(ROUTER)),
                "own executable",
            ),
            (route(None, None), "does not use the AI Router"),
            (
                route(None, Some("https://api.openai.com")),
                "does not use the AI Router",
            ),
            (
                Cli {
                    enabled: false,
                    ..cli("codex", ok())
                },
                "turned off",
            ),
            (cli("work", ok()), "no codex provider"),
        ] {
            let provider = Arc::new(provider);
            let providers: Vec<Arc<dyn Provider>> = vec![provider.clone()];
            let Err(Unanswered::Unsent(why)) = ask(&providers, &message("codex")).await else {
                panic!("{reason}")
            };
            assert!(why.contains(reason), "{why}");
            assert!(provider.asked.lock().unwrap().is_empty(), "{reason}");
        }
    }

    #[tokio::test]
    async fn a_refusal_or_an_empty_answer_is_a_failed_message() {
        let failed = ProviderError::Failed {
            operation: "generate_text",
            detail: "unknown model".into(),
        };
        for (answer, reason) in [
            (Ok(json!({"reply": " "})), "without a reply"),
            (Ok(json!({})), "without a reply"),
            (Err(failed), "unknown model"),
        ] {
            let providers: Vec<Arc<dyn Provider>> = vec![Arc::new(cli("codex", answer))];
            let Err(Unanswered::Failed(why)) = ask(&providers, &message("codex")).await else {
                panic!("{reason}")
            };
            assert!(why.contains(reason), "{why}");
        }
    }
}
