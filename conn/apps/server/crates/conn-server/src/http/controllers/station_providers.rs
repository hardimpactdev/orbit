//! Read-only Station provider inventory.

use axum::{
    Json,
    response::{IntoResponse, Response},
};
use conn_provider::CachedStatus;
use conn_support::{hex::hex, hmac::sha256};
use serde_json::{Value, json};

use super::{app_state, no_store};

/// Read only the small status fields of each configured provider.
pub async fn index() -> Response {
    let state = match app_state().await {
        Ok(state) => state,
        Err(response) => return response,
    };
    let mut providers = Vec::new();
    for provider in state.deps.providers.snapshot().iter() {
        let driver = provider.driver();
        let id = provider.instance_id().as_str();
        provider.with_cached_status(&mut |status| {
            if let Some(view) = provider_view(driver, id, status) {
                providers.push(view);
            }
        });
    }
    no_store(Json(json!({ "providers": providers })).into_response())
}

fn provider_view(driver: &str, id: &str, entry: CachedStatus<'_>) -> Option<Value> {
    if id.is_empty()
        || ![
            conn_provider_claude::DRIVER,
            conn_provider_codex::DRIVER,
            conn_provider_acp::ANTIGRAVITY.driver,
            conn_provider_acp::GROK.driver,
        ]
        .contains(&driver)
    {
        return None;
    }
    // Custom settings keys are free text and can contain account details.
    let instance_id = if id == driver {
        driver.to_owned()
    } else {
        hex(&sha256(id.as_bytes()))
    };
    let auth = match entry.auth_status {
        Some("authenticated") => "authenticated",
        Some("unauthenticated") => "unauthenticated",
        _ => "unknown",
    };
    let version = entry.version.filter(|version| is_version(version));
    Some(json!({
        "driver": driver,
        "instanceId": instance_id,
        "availability": availability(entry),
        "installedVersion": version,
        "authStatus": auth,
    }))
}

fn availability(entry: CachedStatus<'_>) -> &'static str {
    if entry.enabled == Some(false)
        || matches!(entry.status, Some("disabled" | "error"))
        || entry.availability == Some("unavailable")
    {
        return "unavailable";
    }
    // Pending probes report a warning with either value of `installed`.
    if entry.availability == Some("available")
        || (entry.enabled == Some(true)
            && entry.installed == Some(true)
            && entry.status == Some("ready"))
    {
        return "available";
    }
    "unknown"
}

// A CLI can supply a whole line as its version. Only pass known release formats.
fn is_version(version: &str) -> bool {
    fn numeric(part: &str) -> bool {
        !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
    }

    if version.len() > 64 {
        return false;
    }
    let version = version.strip_prefix('v').unwrap_or(version);
    let core = match version.split_once('-') {
        Some((core, suffix)) => {
            let mut parts = suffix.split('.');
            if !matches!(parts.next(), Some("alpha" | "beta" | "rc"))
                || parts.next().is_some_and(|number| !numeric(number))
                || parts.next().is_some()
            {
                return false;
            }
            core
        }
        None => version,
    };
    let Some((major, rest)) = core.split_once('.') else {
        return false;
    };
    let Some((minor, patch)) = rest.split_once('.') else {
        return false;
    };
    numeric(major) && numeric(minor) && numeric(patch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view_of(entry: &Value) -> Option<Value> {
        provider_view(
            entry["driver"].as_str()?,
            entry["instanceId"].as_str()?,
            CachedStatus::from_entry(entry),
        )
    }

    #[test]
    fn only_inventory_fields_survive() {
        let credential = "synthetic".repeat(4);
        let entry = json!({
            "driver": "codex", "instanceId": "codex",
            "enabled": true, "installed": true, "status": "ready", "version": "0.171.0",
            "auth": {"status": "authenticated", "email": credential, "token": credential},
            "config": {"apiKey": credential}, "runtimePaths": {"binary": credential},
            "displayName": credential, "message": credential, "models": [{"prompt": credential}],
        });
        let expected = json!({
            "driver": "codex", "instanceId": "codex", "availability": "available",
            "installedVersion": "0.171.0", "authStatus": "authenticated",
        });
        assert!(
            view_of(&entry) == Some(expected),
            "unexpected public fields"
        );
    }

    #[test]
    fn pending_and_missing_status_stay_unknown() {
        for installed in [false, true] {
            let entry = json!({
                "driver": "claudeAgent", "instanceId": "claudeAgent",
                "enabled": true, "installed": installed, "status": "warning",
            });
            assert_eq!(
                view_of(&entry),
                Some(json!({
                    "driver": "claudeAgent", "instanceId": "claudeAgent",
                    "availability": "unknown", "installedVersion": null, "authStatus": "unknown",
                }))
            );
        }
        assert_eq!(availability(CachedStatus::default()), "unknown");
    }

    #[test]
    fn availability_and_authentication_are_independent() {
        let entry = json!({
            "driver": "grok", "instanceId": "grok", "status": "error",
            "installed": true, "version": "1.0.0", "installedVersion": "1.2.3-rc.1",
            "auth": {"status": "unauthenticated"},
        });
        assert_eq!(
            view_of(&entry),
            Some(json!({
                "driver": "grok", "instanceId": "grok", "availability": "unavailable",
                "installedVersion": "1.2.3-rc.1", "authStatus": "unauthenticated",
            }))
        );
        assert_eq!(
            availability(CachedStatus::from_entry(&json!({"enabled": false}))),
            "unavailable"
        );
        assert_eq!(
            availability(CachedStatus::from_entry(
                &json!({"availability": "unavailable", "status": "ready",
            "enabled": true, "installed": true})
            )),
            "unavailable"
        );
    }

    #[test]
    fn custom_ids_are_stable_and_free_text_is_redacted() {
        let credential = "synthetic".repeat(4);
        let entry = json!({
            "driver": "codex", "instanceId": credential, "auth": {"status": credential},
            "version": format!("1.2.3-{credential}"), "status": credential,
        });
        let view = view_of(&entry).expect("configured instance");
        assert!(
            !view.to_string().contains(&credential),
            "private text escaped"
        );
        assert_eq!(view.get("installedVersion"), Some(&Value::Null));
        assert_eq!(
            view.get("authStatus").and_then(Value::as_str),
            Some("unknown")
        );
        assert!(view_of(&entry).as_ref() == Some(&view), "identity changed");
        let other =
            view_of(&json!({"driver": "codex", "instanceId": "second"})).expect("second instance");
        assert_ne!(view.get("instanceId"), other.get("instanceId"));
        assert!(
            view_of(&json!({"driver": credential, "instanceId": "codex"})).is_none(),
            "unrecognized driver escaped"
        );
    }
}
