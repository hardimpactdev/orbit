//! `node.remove`: the node leaves the fleet. The agent answers first, then stops and
//! disables its own systemd unit.

use std::process::Command;

use serde_json::{Value, json};

use super::Context;

pub fn node_remove(ctx: &Context, _params: &Value) -> Result<Value, String> {
    let systemd = under_systemd();
    Ok(json!({"systemd": systemd, "unit": ctx.agent_unit, "stopping": systemd}))
}

/// systemd sets INVOCATION_ID for every unit it starts.
pub fn under_systemd() -> bool {
    std::env::var_os("INVOCATION_ID").is_some()
}

/// Runs after the reply is sent. Outside systemd (local runs) it does nothing.
pub fn stop_self(ctx: &Context) {
    let unit = ctx.agent_unit.as_str();
    if !under_systemd() {
        tracing::info!("node removed; not running under systemd, so the agent keeps running");
        return;
    }
    tracing::info!(unit, "node removed; disabling and stopping the agent unit");
    // systemctl stops this process; on success nothing after it runs.
    let status = Command::new("systemctl")
        .args(["disable", "--now", unit])
        .status();
    if !matches!(status, Ok(s) if s.success()) {
        tracing::error!(?status, "could not disable {unit}");
    }
}
