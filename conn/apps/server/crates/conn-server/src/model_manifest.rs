//! The adapter manifest and the Hub's public policy share one atomic cache.
//! Keep them separate: a Hub offer must never seed a provider's CLI discovery.
use std::{
    io::{self, Read},
    path::Path,
};

use conn_contract::{OrbitModelCatalog, OrbitModelCatalogAck};
use conn_provider::{
    LiveManifest,
    manifest::{offline_families, valid_catalog},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const FILE_NAME: &str = "model-manifest.json";
// Leave room for both the adapter manifest and the bounded JSON delivery.
// Refuse an oversized file without overwriting a potentially valid cache.
const MAX_CACHE_BYTES: usize = 8 * 1024 * 1024;
const BUNDLED: &str = include_str!("model_manifest/bundled.json");

pub fn live() -> LiveManifest {
    let live = LiveManifest::default();
    if let Ok(manifest) = serde_json::from_str(BUNDLED) {
        live.replace(manifest, Some(offline_families().clone()));
    }
    live
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Cache {
    fetched_at_ms: u64,
    #[serde(default)]
    manifest: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    catalog: Option<OrbitModelCatalog>,
}

impl Cache {
    // Only the policy comes from outside this release. An older build's
    // adapter schema must not invalidate an otherwise usable Hub revision.
    fn valid_policy(&self) -> bool {
        match (&self.catalog, self.revision) {
            (Some(c), Some(r)) => c.revision == r && valid_catalog(c),
            (None, None) => true,
            _ => false,
        }
    }

    fn write(&self, path: &Path) -> Result<(), ApplyError> {
        let bytes = serde_json::to_vec(self).map_err(|_| ApplyError::Storage)?;
        if bytes.len() > MAX_CACHE_BYTES {
            return Err(ApplyError::Storage);
        }
        conn_support::fs::write_atomic(path, &bytes, 0o644).map_err(|_| ApplyError::Storage)
    }
}

/// Run under home ownership, before building instances or recovering runs.
/// An unreadable cache may still be valid. Never overwrite it on a read error.
pub async fn restore(state_dir: &Path, live: LiveManifest) -> bool {
    let path = state_dir.join(FILE_NAME);
    tokio::task::spawn_blocking(move || {
        match std::fs::File::open(&path) {
            Ok(file) => {
                let mut raw = Vec::new();
                if file
                    .take(MAX_CACHE_BYTES as u64 + 1)
                    .read_to_end(&mut raw)
                    .is_err()
                    || raw.len() > MAX_CACHE_BYTES
                {
                    return false;
                }
                if let Ok(mut cache) = serde_json::from_slice::<Cache>(&raw)
                    && cache.valid_policy()
                {
                    // live() starts with this build's adapters. Keep the disk
                    // copy in sync for Orbit without resetting the Hub clock.
                    let Some(build) = live.snapshot() else {
                        return false;
                    };
                    let synced = if cache.manifest == build.manifest {
                        true
                    } else {
                        cache.manifest = build.manifest.clone();
                        cache.write(&path).is_ok()
                    };
                    // A failed migration leaves the old file intact. The policy
                    // was already durable and is still usable in memory.
                    if let Some(catalog) = cache.catalog {
                        live.replace(build.manifest.clone(), Some(catalog));
                    }
                    return synced;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
        let Some(manifest) = compact_json(BUNDLED) else {
            return false;
        };
        let now = conn_support::time::now_ms();
        let contents = format!(r#"{{"fetchedAtMs":{now},"manifest":{manifest}}}"#);
        conn_support::fs::write_atomic(&path, contents.as_bytes(), 0o644).is_ok()
    })
    .await
    .unwrap_or(false)
}

#[derive(Debug)]
pub enum ApplyError {
    Invalid,
    Conflict,
    Storage,
}

/// The lock covers comparison, rename, and publication, even if the HTTP
/// caller disconnects during fsync. Readers keep the old snapshot until rename.
pub fn apply(
    deps: &crate::methods::Deps,
    catalog: OrbitModelCatalog,
) -> Result<OrbitModelCatalogAck, ApplyError> {
    if !valid_catalog(&catalog) {
        return Err(ApplyError::Invalid);
    }
    let _writer = deps
        .catalog_writer
        .lock()
        .map_err(|_| ApplyError::Storage)?;
    let snapshot = deps.model_manifest.snapshot().ok_or(ApplyError::Storage)?;
    let revision = catalog.revision;
    if let Some(current) = &snapshot.catalog
        && revision <= current.revision
    {
        return if &catalog == current {
            Ok(OrbitModelCatalogAck {
                applied: false,
                revision,
            })
        } else {
            Err(ApplyError::Conflict)
        };
    }
    let path = deps
        .environment
        .as_ref()
        .ok_or(ApplyError::Storage)?
        .state_dir
        .join(FILE_NAME);
    let cache = Cache {
        fetched_at_ms: conn_support::time::now_ms(),
        manifest: snapshot.manifest.clone(),
        revision: Some(revision),
        catalog: Some(catalog),
    };
    cache.write(&path)?;
    deps.model_manifest.replace(cache.manifest, cache.catalog);
    deps.provider_status.bump();
    Ok(OrbitModelCatalogAck {
        applied: true,
        revision,
    })
}

/// The JSON text without the white space between tokens, in its own key order, as
/// `JSON.stringify` writes a value it parsed. `None` when it is not JSON.
fn compact_json(text: &str) -> Option<String> {
    serde_json::from_str::<serde::de::IgnoredAny>(text).ok()?;
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    for c in text.chars() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
            out.push(c);
        } else if !c.is_ascii_whitespace() {
            out.push(c);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_section(section: &Value) -> bool {
        let Some(models) = section["models"].as_array() else {
            return false;
        };
        let mut slugs = std::collections::HashSet::new();
        for model in models {
            let Some(slug) = model["slug"].as_str() else {
                return false;
            };
            if slug.trim().is_empty()
                || !slugs.insert(slug)
                || !model["name"].is_string()
                || !model["profile"].is_null()
                    && !model["profile"]
                        .as_str()
                        .is_some_and(|key| section["profiles"][key].is_object())
            {
                return false;
            }
        }
        section
            .pointer("/defaults/chat")
            .and_then(Value::as_str)
            .is_none_or(|id| slugs.contains(id))
    }

    #[test]
    fn bundled_sections_have_valid_profiles_defaults_and_adapters() {
        let bundled: Value = serde_json::from_str(BUNDLED).unwrap();
        let sections = bundled["providers"].as_object().unwrap();
        assert!(!sections.is_empty());
        assert!(sections.values().all(valid_section));
        assert!(conn_provider_claude::catalog::manifest_adapters_are_valid(
            &bundled
        ));
    }

    #[test]
    fn compact_json_keeps_order_and_strings() {
        assert_eq!(
            compact_json("{ \"b\" : [1, 2],\n \"a\": \"x y \\\" z\" }").unwrap(),
            r#"{"b":[1,2],"a":"x y \" z"}"#
        );
        assert!(compact_json("{nope").is_none());
    }

    /// The file Orbit reads holds the bundled manifest, and the providers get it too.
    #[tokio::test(flavor = "current_thread")]
    async fn start_writes_the_bundled_manifest_and_gives_it_to_the_providers() {
        let dir = std::env::temp_dir().join(format!("conn-manifest-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(restore(&dir, live()).await);
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join(FILE_NAME)).unwrap()).unwrap();
        assert!(written["fetchedAtMs"].as_i64().unwrap() > 0);
        let bundled: Value = serde_json::from_str(BUNDLED).unwrap();
        assert_eq!(written["manifest"], bundled);
        assert_eq!(bundled["version"], 1);
        let live = live();
        assert!(matches!(live.provider_catalog("codex"), Some(Some(_))));
        assert!(matches!(
            live.provider_catalog("claudeAgent"),
            Some(Some(_))
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn model_family_upgrade_refreshes_adapters_and_retains_hub_policy() {
        let dir = std::env::temp_dir().join(conn_support::uuid_v4());
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        let bundled: Value = serde_json::from_str(BUNDLED).unwrap();
        let mut old = bundled.clone();
        old["providers"]["claudeAgent"]["models"][0]["name"] = Value::from("Old name");
        old["providers"]["codex"]["defaults"]["chat"] = Value::from("gpt-6-astra");
        old["compatibility"][0]["recommendedRange"] = Value::from(">=0.1.0");
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../../../contracts/ai-router-models.json"
        ))
        .unwrap();
        let policy = &fixture["pin"]["answer"]["catalog"];
        for has_policy in [false, true] {
            let mut cached = serde_json::json!({"manifest":old,"fetchedAtMs":123});
            if has_policy {
                cached["revision"] = policy["revision"].clone();
                cached["catalog"] = policy.clone();
            }
            std::fs::write(&path, serde_json::to_vec(&cached).unwrap()).unwrap();
            let loaded = live();
            assert!(restore(&dir, loaded.clone()).await);
            let snapshot = loaded.snapshot().unwrap();
            assert_eq!(snapshot.manifest, bundled);
            let expected = if has_policy {
                serde_json::from_value(policy.clone()).unwrap()
            } else {
                offline_families().clone()
            };
            assert_eq!(snapshot.catalog.as_ref(), Some(&expected));
            cached["manifest"] = bundled.clone();
            let migrated = std::fs::read(&path).unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&migrated).unwrap(), cached);
            let restarted = live();
            assert!(restore(&dir, restarted.clone()).await);
            assert_eq!(
                restarted.snapshot().unwrap().catalog.as_ref(),
                Some(&expected)
            );
            assert_eq!(std::fs::read(&path).unwrap(), migrated);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn model_family_corruption_uses_bundled_defaults_and_grok_cli() {
        let dir = std::env::temp_dir().join(conn_support::uuid_v4());
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        std::fs::write(&path, b"{").unwrap();
        let fallback = live();
        assert!(restore(&dir, fallback.clone()).await);
        let snapshot = fallback.snapshot().unwrap();
        assert_eq!(
            snapshot.manifest,
            serde_json::from_str::<Value>(BUNDLED).unwrap()
        );
        for (driver, count) in [("claudeAgent", 4), ("codex", 4), ("antigravity", 1)] {
            let entry = fallback.classify(serde_json::json!({"driver":driver,"status":"ready",
                "models":snapshot.manifest["providers"][driver]["models"]}));
            let visible: Vec<_> = entry["models"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["isLegacy"] == false)
                .collect();
            assert_eq!(visible.len(), count, "{driver}");
            for row in visible {
                let key = row["capabilities"]["family"]["key"].as_str().unwrap();
                assert_eq!(
                    conn_provider::manifest::resolve_family(&entry, key).unwrap(),
                    row["slug"]
                );
            }
        }
        let grok = fallback.classify(serde_json::json!({
            "driver":"grok","enabled":true,"installed":true,"status":"ready",
            "models":[{"slug":"grok-4.7","isDefault":true},{"slug":"grok-4.6"}]
        }));
        assert_eq!(
            conn_provider::manifest::resolve_family(&grok, "grok").unwrap(),
            "grok-4.7"
        );
        assert_eq!(grok["models"][0]["isDefault"], true);
        assert_eq!(grok["models"][0]["isLegacy"], false);
        assert_eq!(grok["models"][1]["isLegacy"], true);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Conn's Grok row: the CLI proven live through the AI router is recommended; nothing
    /// newer than T3's floor is called broken.
    #[test]
    fn grok_recommends_the_cli_proven_through_the_router() {
        let bundled: Value = serde_json::from_str(BUNDLED).unwrap();
        let grok = bundled["compatibility"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["driver"] == "grok")
            .unwrap();
        assert_eq!(grok["recommendedRange"], ">=1.0.106");
        assert_eq!(
            grok["ranges"],
            serde_json::json!([{"range": ">=1.0.13", "status": "supported"},
                {"range": "<1.0.13", "status": "broken"}])
        );
    }

    /// The compatibility rows of upstream `1068d8a6c6` plus Antigravity manifest updates:
    /// version patterns, and Antigravity 1.5.22 or newer recommended for T3 0.1.10 and later,
    /// below 1.5.1 broken. Fable 5.2 keeps its Fast Mode.
    #[test]
    fn the_bundled_compatibility_follows_upstream() {
        let bundled: Value = serde_json::from_str(BUNDLED).unwrap();
        let rows = bundled["compatibility"].as_array().unwrap();
        let antigravity = rows
            .iter()
            .find(|r| r["driver"] == "antigravity" && r["t3CodeRange"] == ">=0.1.10")
            .unwrap();
        assert_eq!(antigravity["recommendedRange"], ">=1.5.22 <2");
        assert_eq!(
            antigravity["ranges"],
            serde_json::json!([{"range": ">=1.5.1 <2", "status": "supported"},
                {"range": "<1.5.1", "status": "broken"}])
        );
        assert_eq!(
            antigravity["versionPattern"],
            r"^(?:agy_acp_server_)?(\d+\.\d+\.\d+)(?:-[0-9A-Za-z.-]+)?$"
        );
        for driver in ["cursor", "muse"] {
            assert!(
                rows.iter()
                    .any(|r| r["driver"] == driver && r["versionPattern"].is_string()),
                "{driver}"
            );
        }
        let fable = &bundled["providers"]["claudeAgent"]["profiles"]["fable-5-2"];
        assert!(fable.to_string().contains("fastMode"), "{fable}");
    }

    /// Each Claude model the bundled manifest lists decodes as the config's wire type, so an
    /// audit refresh that breaks the contract fails here, not in `server.getConfig`.
    #[test]
    fn the_bundled_claude_models_follow_the_contract() {
        let bundled: Value = serde_json::from_str(BUNDLED).unwrap();
        assert!(conn_provider_claude::catalog::manifest_adapters_are_valid(
            &bundled
        ));
        let models = conn_provider_claude::catalog::current_provider_models(&live(), 0);
        assert!(!models.is_empty());
        for model in models {
            let decoded: Result<conn_contract::ServerProvidersItemItemModelsItem, _> =
                conn_contract::from_json(model.clone());
            assert!(decoded.is_ok(), "{model}");
        }
    }
}
