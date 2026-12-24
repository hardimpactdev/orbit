//! The Hub's model catalog on disk. The last one received survives a restart and a Hub
//! outage. Until the first arrives, the server offers what its CLIs report.
use std::{
    io::{self, Read},
    path::Path,
};

use conn_contract::{OrbitModelCatalog, OrbitModelCatalogAck};
use conn_provider::{LiveManifest, manifest::valid_catalog};
use serde::{Deserialize, Serialize};

pub const FILE_NAME: &str = "model-manifest.json";
/// Room for the bounded JSON delivery.
const MAX_CACHE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Cache {
    fetched_at_ms: u64,
    /// Absent in a file from a server that had not received a catalog.
    catalog: Option<OrbitModelCatalog>,
    revision: Option<u64>,
}

/// Run under home ownership, before building instances or recovering runs. `false`: the file
/// could not be used. It stays as it is until the Hub delivers a catalog again.
pub async fn restore(state_dir: &Path, live: LiveManifest) -> bool {
    let path = state_dir.join(FILE_NAME);
    tokio::task::spawn_blocking(move || {
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(e) => return e.kind() == io::ErrorKind::NotFound,
        };
        let mut raw = Vec::new();
        if file
            .take(MAX_CACHE_BYTES as u64 + 1)
            .read_to_end(&mut raw)
            .is_err()
            || raw.len() > MAX_CACHE_BYTES
        {
            return false;
        }
        match serde_json::from_slice::<Cache>(&raw) {
            Ok(Cache {
                catalog: Some(catalog),
                revision,
                ..
            }) if revision == Some(catalog.revision) && valid_catalog(&catalog) => {
                live.replace(catalog);
                true
            }
            Ok(Cache { catalog: None, .. }) => true,
            _ => false,
        }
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
/// caller disconnects during fsync. Readers keep the old catalog until rename.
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
    let revision = catalog.revision;
    if let Some(current) = deps.model_manifest.catalog()
        && revision <= current.revision
    {
        return if catalog == *current {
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
    let bytes = serde_json::to_vec(&Cache {
        fetched_at_ms: conn_support::time::now_ms(),
        revision: Some(revision),
        catalog: Some(catalog.clone()),
    })
    .map_err(|_| ApplyError::Storage)?;
    if bytes.len() > MAX_CACHE_BYTES {
        return Err(ApplyError::Storage);
    }
    conn_support::fs::write_atomic(&path, &bytes, 0o644).map_err(|_| ApplyError::Storage)?;
    deps.model_manifest.replace(catalog);
    deps.provider_status.bump();
    Ok(OrbitModelCatalogAck {
        applied: true,
        revision,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn temp_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("conn-manifest-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A file an earlier server wrote, with its built-in `manifest`, keeps its catalog.
    #[tokio::test]
    async fn model_family_restart_restores_the_received_catalog() {
        let dir = temp_dir();
        let path = dir.join(FILE_NAME);
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../../../contracts/ai-router-models.json"
        ))
        .unwrap();
        let catalog = &fixture["pin"]["answer"]["catalog"];
        let written = json!({"fetchedAtMs": 123, "manifest": {"version": 1},
            "revision": catalog["revision"], "catalog": catalog})
        .to_string();
        std::fs::write(&path, &written).unwrap();
        let live = LiveManifest::default();
        assert!(restore(&dir, live.clone()).await);
        assert_eq!(
            json!(*live.catalog().expect("the cached catalog applies")),
            *catalog
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), written);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn model_family_without_a_usable_cache_there_is_no_catalog() {
        let dir = temp_dir();
        let path = dir.join(FILE_NAME);
        let live = LiveManifest::default();
        assert!(restore(&dir, live.clone()).await, "a fresh server");
        assert!(!path.exists());
        for (text, usable) in [
            (r#"{"fetchedAtMs":1,"manifest":{"version":1}}"#, true),
            ("{", false),
            (r#"{"fetchedAtMs":1,"revision":1,"catalog":{}}"#, false),
        ] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(restore(&dir, live.clone()).await, usable, "{text}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
        assert!(live.catalog().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
