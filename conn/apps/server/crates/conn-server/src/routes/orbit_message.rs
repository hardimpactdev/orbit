//! `POST /api/orbit/message`: one short real message from a provider's CLI on this machine, which the Orbit rollout
//! asks for before other machines get the same versions. It uses the provider instance's own settings, so it takes the
//! same path to the AI Router as a thread, and it starts no thread.
use std::{sync::Arc, time::Duration};

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use conn_contract::from_json;
use conn_provider::{Provider, ProviderError, TextGenerationRequest};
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

/// Answers `{"answered": true}`, or `{"answered": false, "reason"}` when the CLI, the AI Router or the model did not.
pub(super) async fn send(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<Message>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, Response> {
    let Json(message) = body.map_err(|_| StatusCode::BAD_REQUEST.into_response())?;
    super::delivery::authorize_agent(&state, &headers, &message.environment_id).await?;
    let answer = ask(&state.deps.providers.snapshot(), &message).await;
    Ok(Json(match answer {
        Ok(()) => json!({"answered": true}),
        Err(reason) => json!({
            "answered": false,
            "reason": conn_provider_support::redact::bounded(&reason, MAX_REASON),
        }),
    }))
}

async fn ask(providers: &[Arc<dyn Provider>], message: &Message) -> Result<(), String> {
    // The machine's standard instance has the driver's own name. Another one may use another account or path.
    let provider = providers
        .iter()
        .find(|p| p.driver() == message.driver && p.instance_id().as_str() == message.driver)
        .ok_or_else(|| format!("This Conn Server has no {} provider.", message.driver))?;
    let model_selection = from_json(json!({"instanceId": message.driver, "model": message.model}))
        .map_err(|_| "The model is not valid.".to_owned())?;
    let folder = Folder::new().await.map_err(|e| e.to_string())?;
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
        .map_err(|_| "The CLI did not answer in time.".to_owned())?;
    match answer {
        Ok(value)
            if value["reply"]
                .as_str()
                .is_some_and(|r| !r.trim().is_empty()) =>
        {
            Ok(())
        }
        Ok(_) => Err("The CLI answered without a reply.".into()),
        Err(ProviderError::Failed { detail, .. }) => Err(detail),
        Err(ProviderError::Unsupported { .. }) => {
            Err("The provider is turned off on this Conn Server.".into())
        }
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use conn_provider::{BoxFuture, OpenSessionInput, OpenedSession, ProviderResult};

    use super::*;

    struct Cli {
        id: conn_contract::ProviderInstanceId,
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

    fn cli(id: &str, answer: ProviderResult<Value>) -> Arc<Cli> {
        Arc::new(Cli {
            id: from_json(json!(id)).unwrap(),
            answer,
            asked: Mutex::default(),
        })
    }

    fn message(driver: &str) -> Message {
        from_value(json!({"environmentId": "e", "driver": driver, "model": "gpt-9-sol"}))
    }

    fn from_value(value: Value) -> Message {
        serde_json::from_value(value).unwrap()
    }

    #[tokio::test]
    async fn a_message_runs_the_exact_model_on_the_standard_instance() {
        let other = cli("work", Ok(json!({"reply": "OK"})));
        let codex = cli("codex", Ok(json!({"reply": "OK"})));
        let providers: Vec<Arc<dyn Provider>> = vec![other.clone(), codex.clone()];
        ask(&providers, &message("codex")).await.unwrap();
        assert!(other.asked.lock().unwrap().is_empty());
        let asked = codex.asked.lock().unwrap().clone();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].model_selection.model, json!("gpt-9-sol"));
        assert!(!asked[0].investigate);
        // Without its driver there is nothing to ask, never another provider instead.
        let error = ask(&providers, &message("grok")).await.unwrap_err();
        assert!(error.contains("no grok provider"), "{error}");
    }

    #[tokio::test]
    async fn a_refusal_or_an_empty_answer_is_no_message() {
        for (answer, reason) in [
            (Ok(json!({"reply": " "})), "without a reply"),
            (Ok(json!({})), "without a reply"),
            (
                Err(ProviderError::Failed {
                    operation: "generate_text",
                    detail: "unknown model".into(),
                }),
                "unknown model",
            ),
            (
                Err(ProviderError::Unsupported {
                    operation: "generate_text",
                }),
                "turned off",
            ),
        ] {
            let providers: Vec<Arc<dyn Provider>> = vec![cli("codex", answer)];
            let error = ask(&providers, &message("codex")).await.unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
    }
}
