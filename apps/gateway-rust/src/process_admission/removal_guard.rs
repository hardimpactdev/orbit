//! Private, read-only provider for installed PHP Process removal guards.

use std::{process::Stdio, time::Duration};

use laravel::axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::activity_http::{Answer, error};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    allowed: bool,
    status: Option<u16>,
    body: Option<Value>,
}

impl Reply {
    fn answer(self) -> Result<(), Answer> {
        match (self.allowed, self.status, self.body) {
            (true, None, None) => Ok(()),
            (false, Some(status), Some(body))
                if (400..600).contains(&status)
                    && body["error"]["code"]
                        .as_str()
                        .is_some_and(|code| !code.is_empty())
                    && body["error"]["message"].is_string()
                    && (body["error"]["details"].is_array()
                        || body["error"]["details"].is_object()) =>
            {
                let status = StatusCode::from_u16(status).map_err(|_| unavailable())?;
                Err((status, body, None))
            }
            _ => Err(unavailable()),
        }
    }
}

/// Call after binding, access checks and replay, before reserving the deletion.
pub async fn check(process: i64) -> Result<(), Answer> {
    let php = std::env::var_os("ORBIT_RUST_PROVIDER_PHP").ok_or_else(unavailable)?;
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new(php)
            .arg("artisan")
            .arg("orbit:engine-process-removal-guard")
            .arg(process.to_string())
            .env_remove("APP_KEY")
            .env_remove("APP_PREVIOUS_KEYS")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| unavailable())?
    .map_err(|_| unavailable())?;
    if !output.status.success() {
        return Err(unavailable());
    }
    serde_json::from_slice::<Reply>(&output.stdout)
        .map_err(|_| unavailable())?
        .answer()
}

fn unavailable() -> Answer {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "process.removal_guard_unavailable",
        "The Process removal guard is unavailable.",
        json!({}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_provider_denial_envelope() {
        let body = json!({"error":{"code":"process.required_by_ai_router","message":"Disable ai-router first.","details":[]}});
        let reply: Reply =
            serde_json::from_value(json!({"allowed":false,"status":409,"body":body})).unwrap();
        let (status, received, _) = reply.answer().unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(received, body);
    }

    #[test]
    fn requires_explicit_well_formed_allow_or_denial() {
        let reply: Reply = serde_json::from_value(json!({"allowed":true})).unwrap();
        assert!(reply.answer().is_ok());
        let reply: Reply = serde_json::from_value(json!({"allowed":false,"status":200})).unwrap();
        assert_eq!(
            reply.answer().unwrap_err().0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
}
