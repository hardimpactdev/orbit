//! `conn.message`: the one short real message a provider rollout asks of its first machine. The machine's own Conn
//! Server starts the CLI, so the message takes the path every thread there takes.

use orbit_agent::provider_cli::AgentCli;
use orbit_proto::ActionError;
use orbit_proto::conn::{MESSAGE_TIMEOUT, MESSAGE_UNAVAILABLE, Message};
use serde_json::{Value, json};

use super::{Context, providers::Host};

pub(super) fn send(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let message: Message =
        serde_json::from_value(params.clone()).map_err(|e| format!("params: {e}"))?;
    let cli = AgentCli::ALL
        .into_iter()
        .find(|cli| cli.folder() == message.cli)
        .ok_or("params: cli names no provider CLI")?;
    let session = Host::live(&ctx.roles)
        .relay_prompt(&message.environment_id)
        .map_err(|error| {
            ActionError::coded(
                MESSAGE_UNAVAILABLE,
                orbit_redact::redact_credentials(&error),
            )
        })?;
    let http = orbit_http::hardened_client(std::time::Duration::from_secs(5), MESSAGE_TIMEOUT)
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    // Actions run on a blocking thread of the agent's runtime.
    tokio::runtime::Handle::current().block_on(session.message(
        &http,
        &message.environment_id,
        cli.driver(),
        &message.model,
        &message.router,
    ))?;
    Ok(json!({}))
}
