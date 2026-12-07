//! The Gateway's one read of AI Router data: the snapshot the collector wrote to Valkey under
//! [`keys::SNAPSHOT`](crate::keys::SNAPSHOT). The Gateway never asks CLIProxyAPI or the collector for quota or models.
//!
//! The read is the collector's own ([`Collector::snapshot`](crate::collector::Collector)): the stored JSON with windows
//! whose reset has passed dropped and the provider pools compiled again from the accounts.

use orbit_extension::{Host, HostResult, Refusal};
use serde_json::Value;

use crate::{
    collector::{Cache, SNAPSHOT_KEY},
    quota::{array, now, text},
    setup::Setup,
    snapshot,
    valkey::Valkey,
};

/// The collector's snapshot, as it wrote it, made fresh for now.
///
/// Its shape is Orbit's: `accounts` (each with `id`, `provider`, `label`, `disabled`, `status`, `windows` and more),
/// `providers` (pools: `provider`, `accounts`, `windows` averaged over the enabled accounts), `models` (`id`,
/// `provider`), `offered` (model ids by provider) and `collected_at`.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot(Value);

impl Snapshot {
    /// The snapshot from its stored JSON text, made fresh at `now` (Unix seconds).
    ///
    /// # Errors
    ///
    /// 502 `ai_router.snapshot_unavailable` when the text is not a JSON object.
    pub fn parse(raw: &str, now: f64) -> HostResult<Self> {
        match serde_json::from_str::<Value>(raw) {
            Ok(v) if v.is_object() => Ok(Self(snapshot::fresh(v, now))),
            _ => Err(unavailable()),
        }
    }

    /// The whole snapshot.
    pub fn as_json(&self) -> &Value {
        &self.0
    }

    /// When the collector wrote it, RFC 3339.
    pub fn collected_at(&self) -> Option<&str> {
        self.0["collected_at"].as_str()
    }

    /// Every account.
    pub fn accounts(&self) -> &[Value] {
        array(&self.0["accounts"])
    }

    /// The provider pools, by provider name.
    pub fn providers(&self) -> &[Value] {
        array(&self.0["providers"])
    }

    /// One provider's pool. `xai` names Grok, as the collector's CodexBar view does.
    pub fn provider(&self, provider: &str) -> Option<&Value> {
        let provider = if provider == "xai" { "grok" } else { provider };
        self.providers()
            .iter()
            .find(|p| text(&p["provider"]) == provider)
    }

    /// The models CLIProxyAPI offers: `{id, provider}`.
    pub fn models(&self) -> &[Value] {
        array(&self.0["models"])
    }

    /// The CodexBar plugin's view (`/api/v1/usage`).
    pub fn codexbar(&self) -> Value {
        snapshot::codexbar(&self.0)
    }

    /// The quota-stats view (`/v1/quota-stats`).
    pub fn quota_stats(&self) -> Value {
        snapshot::quota_stats(&self.0)
    }
}

fn unavailable() -> Refusal {
    Refusal::new(
        502,
        "ai_router.snapshot_unavailable",
        "The ai-router snapshot could not be read from shared Valkey.",
    )
}

/// Reads the snapshot through the setup's cache connection. `None` until the collector has written one.
///
/// # Errors
///
/// 502 `ai_router.snapshot_unavailable` when the connection is gone or Valkey cannot be read.
pub async fn read(host: &dyn Host, setup: &Setup) -> HostResult<Option<Snapshot>> {
    let connection = host
        .database_connection(&setup.cache_connection)
        .await?
        .ok_or_else(unavailable)?;
    let cache = Valkey {
        host: connection.host.ok_or_else(unavailable)?,
        port: connection.port,
        username: connection.username,
        password: connection.password.expose().to_owned(),
    };
    read_from(&cache).await
}

pub(crate) async fn read_from(cache: &impl Cache) -> HostResult<Option<Snapshot>> {
    match cache.get(SNAPSHOT_KEY).await.map_err(|_| unavailable())? {
        Some(raw) => Snapshot::parse(&raw, now()).map(Some),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::valkey::tests::Server;

    #[tokio::test]
    async fn reads_the_collectors_snapshot_from_valkey_and_drops_ended_windows() {
        let server = Server::start().await;
        assert_eq!(read_from(&server.client()).await.unwrap(), None);
        server.values.lock().unwrap().insert(
            SNAPSHOT_KEY.into(),
            json!({
                "accounts": [
                    {"id": "a", "provider": "grok", "label": "A", "disabled": false, "windows": [
                        {"label": "7d", "used_percent": 40, "resets_at": "2999-01-01T00:00:00Z"},
                        {"label": "5h", "used_percent": 90, "resets_at": "2000-01-01T00:00:00Z"}
                    ]},
                    {"id": "b", "provider": "codex", "label": "B", "disabled": true, "windows": []}
                ],
                "providers": [],
                "models": [{"id": "grok-4", "provider": "grok"}],
                "collected_at": "2026-12-07T10:00:00Z"
            })
            .to_string(),
        );
        let snapshot = read_from(&server.client()).await.unwrap().unwrap();
        assert_eq!(snapshot.collected_at(), Some("2026-12-07T10:00:00Z"));
        assert_eq!(snapshot.accounts().len(), 2);
        assert_eq!(
            snapshot.models(),
            [json!({"id": "grok-4", "provider": "grok"})]
        );
        // Pools come from the accounts again, without the window whose reset passed.
        let grok = snapshot.provider("xai").unwrap();
        assert_eq!(grok["windows"].as_array().unwrap().len(), 1);
        assert_eq!(grok["windows"][0]["label"], "7d");
        assert!(snapshot.provider("codex").is_some());
        assert_eq!(snapshot.codexbar()["providers"][0]["id"], "codex");
        assert_eq!(
            snapshot.quota_stats()["providers"]["grok"]["remaining_percent"],
            60.0
        );
    }

    #[tokio::test]
    async fn a_snapshot_that_is_no_object_or_an_unreachable_cache_is_unavailable() {
        let server = Server::start().await;
        server
            .values
            .lock()
            .unwrap()
            .insert(SNAPSHOT_KEY.into(), "[1]".into());
        let err = read_from(&server.client()).await.unwrap_err();
        assert_eq!(err.code, "ai_router.snapshot_unavailable");
        let gone = Valkey {
            host: "127.0.0.1".into(),
            port: 1,
            username: String::new(),
            password: String::new(),
        };
        assert_eq!(
            read_from(&gone).await.unwrap_err().code,
            "ai_router.snapshot_unavailable"
        );
    }
}
