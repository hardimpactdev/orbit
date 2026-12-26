//! The agent-device sessions of the Device panel's own hosts (`AgentDeviceTarget.ts`): a session
//! name, and a config file that points agent-device at the host's daemon. The device tools use
//! neither.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::{Value, json};

use crate::{host::AgentEndpoint, http};

fn key(value: &str) -> String {
    let mut hex = conn_support::hex::hex(&conn_support::hmac::sha256(value.as_bytes()));
    hex.truncate(24);
    hex
}

/// `agentDeviceSession`.
pub(crate) fn session_name(thread_id: &str, host_id: &str, device_id: &str) -> String {
    format!(
        "t3-{}",
        key(&json!([thread_id, host_id, device_id]).to_string())
    )
}

/// `agentDeviceConfigPath`: one file per host.
pub(crate) fn config_path(state_dir: &Path, host_id: &str) -> PathBuf {
    state_dir
        .join("device")
        .join("hosts")
        .join(format!("{}.json", key(host_id)))
}

/// `writeAgentDeviceConfig`. Blocking.
pub(crate) fn write_config(file: &Path, endpoint: &AgentEndpoint) -> std::io::Result<()> {
    let content = json!({
        "daemonBaseUrl": endpoint.base_url,
        "daemonAuthToken": endpoint.token,
    })
    .to_string();
    if std::fs::read_to_string(file).is_ok_and(|current| current == content) {
        return Ok(());
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    conn_support::fs::write_atomic(file, content.as_bytes(), 0o600)
}

/// `releaseAgentDeviceSession`: closes a session on a running daemon; one already gone counts.
pub(crate) async fn release_session(endpoint: &AgentEndpoint, session: &str) -> Result<(), String> {
    let body = json!({
        "jsonrpc": "2.0",
        "id": session,
        "method": "agent_device.command",
        "params": { "command": "close", "session": session, "positionals": [], "flags": {} },
    });
    let auth = format!("Bearer {}", endpoint.token);
    let answer = http::fetch(
        "POST",
        &format!("{}/rpc", endpoint.base_url),
        &[("authorization", &auth)],
        Some(&body),
        Duration::from_secs(15),
        http::MAX_JSON_BYTES,
    )
    .await?;
    if answer.status != 404 && !(200..300).contains(&answer.status) {
        return Err(format!("HTTP {}", answer.status));
    }
    let value: Value = serde_json::from_slice(&answer.body).map_err(|e| e.to_string())?;
    if value.pointer("/result/ok") == Some(&Value::Bool(true))
        || value.pointer("/error/data/code").and_then(Value::as_str) == Some("SESSION_NOT_FOUND")
    {
        Ok(())
    } else {
        Err("unexpected close answer".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn testdata() -> Value {
        serde_json::from_str(include_str!("../testdata/sessions.json")).unwrap_or(Value::Null)
    }

    #[test]
    fn session_names_match_upstream() {
        let data = testdata();
        for case in data["sessions"].as_array().cloned().unwrap_or_default() {
            let s = |k: &str| case[k].as_str().unwrap_or_default().to_owned();
            assert_eq!(
                session_name(&s("threadId"), &s("hostId"), &s("deviceId")),
                s("session"),
                "session name"
            );
        }
    }
}
