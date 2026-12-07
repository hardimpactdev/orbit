//! The collector's API and MCP tools:
//!
//! - `POST /api/v1/ai-router` (`ai-router:setup`, tool `ai-router-setup`) with `{node, cache_connection, cliproxy_url,
//!   cliproxy_management_key, cliproxy_client_key?}` answers 200 with the status once the collector is set up.
//! - `DELETE /api/v1/ai-router` (`ai-router:destroy`, tool `ai-router-destroy`) answers 200 with the status once the
//!   collector is gone.
//!
//! Both wait for the core Operations they start and answer the refusals of [`crate::setup`]. Neither ever shows a key
//! or a token.

use std::sync::Arc;

use axum::body::Bytes;
use laravel::{container::Inject, routing::Router};
use orbit_extension::{Host, HostResult, Refusal, Tool};
use serde_json::{Value, json};

use crate::setup::{self, Timing};

/// The envelope of a refusal, as the Gateway's own: `{"error": {"code", "message", "details"?}}`.
fn envelope(refusal: &Refusal) -> Value {
    let mut error = json!({"code": refusal.code, "message": refusal.message});
    if let Some(details) = &refusal.details {
        error["details"] = details.clone();
    }
    json!({ "error": error })
}

fn answer(result: HostResult<Value>) -> laravel::http::Response {
    let (status, body) = match result {
        Ok(data) => (200, data),
        Err(refusal) => (refusal.status, envelope(&refusal)),
    };
    let status = axum::http::StatusCode::from_u16(status)
        .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    laravel::http::IntoResponse::into_response(axum::response::IntoResponse::into_response((
        status,
        axum::Json(body),
    )))
}

async fn setup(host: &dyn Host, body: &Value, timing: Timing) -> HostResult<Value> {
    let input = setup::input(body)?;
    let status = setup::run_setup(host, input, timing).await?;
    Ok(json!({"data": status.to_json()}))
}

async fn destroy(host: &dyn Host, timing: Timing) -> HostResult<Value> {
    let status = setup::run_destroy(host, timing).await?;
    Ok(json!({"data": status.to_json()}))
}

fn parse(body: &[u8]) -> HostResult<Value> {
    serde_json::from_slice(body)
        .map_err(|e| Refusal::new(422, "validation_failed", format!("body: {e}")))
}

pub(crate) fn routes(route: &mut Router, timing: Timing) {
    route.post(
        "/ai-router",
        move |host: Inject<dyn Host>, body: Bytes| async move {
            answer(match parse(&body) {
                Ok(body) => setup(&*host, &body, timing).await,
                Err(refusal) => Err(refusal),
            })
        },
    );
    route.delete("/ai-router", move |host: Inject<dyn Host>| async move {
        answer(destroy(&*host, timing).await)
    });
}

pub(crate) fn tools(timing: Timing) -> Vec<Tool> {
    vec![
        Tool::hosted(
            "ai-router-setup",
            "Set up the AI Router collector on a node: check the Valkey connection and the node, then create the collector's firewall rule, Process and Route collector.ai-router.<suffix>. Safe to run again with the same input.",
            json!({
                "type": "object",
                "properties": {
                    "node": {"type": "string", "description": "The node that runs the collector and reaches CLIProxyAPI."},
                    "cache_connection": {"type": "string", "description": "The slug of the redis database connection for shared Valkey."},
                    "cliproxy_url": {"type": "string", "description": "CLIProxyAPI's Management API origin as the collector reaches it, such as http://127.0.0.1:8317."},
                    "cliproxy_management_key": {"type": "string", "description": "CLIProxyAPI's management key."},
                    "cliproxy_client_key": {"type": "string", "description": "Optional: an entry of CLIProxyAPI's api-keys for routed clients."}
                },
                "required": ["node", "cache_connection", "cliproxy_url", "cliproxy_management_key"],
                "additionalProperties": false
            }),
            move |host: Arc<dyn Host>, arguments: Value| async move {
                setup(&*host, &arguments, timing).await
            },
        ),
        Tool::hosted(
            "ai-router-destroy",
            "Remove the AI Router collector: its Process, its Route and its firewall rule, and the stored keys and tokens. Valkey's data stays. Refused while an extension that needs ai-router is enabled.",
            json!({"type": "object", "properties": {}, "additionalProperties": false}),
            move |host: Arc<dyn Host>, _arguments: Value| async move { destroy(&*host, timing).await },
        ),
    ]
}
