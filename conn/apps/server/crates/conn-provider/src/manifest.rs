//! What the server shares with its providers: [`LiveManifest`], its model manifest (T3's
//! `ModelManifest.current`), and [`StatusNotifier`], how a provider reports that its
//! entry changed.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock, RwLock};

use conn_contract::{OrbitCatalogModel, OrbitModelCatalog, ProviderModelFamily, to_json};
use serde_json::{Value, json};

/// Static metadata for the shipped models. Also reserves the wire keys when
/// a family is unavailable or absent from the current Hub snapshot.
pub fn offline_families() -> &'static OrbitModelCatalog {
    static OFFLINE: OnceLock<OrbitModelCatalog> = OnceLock::new();
    OFFLINE.get_or_init(|| {
        serde_json::from_str(include_str!("offline_families.json"))
            .expect("checked-in offline family metadata")
    })
}

fn provider_name(driver: &str) -> &str {
    match driver {
        "claudeAgent" => "claude",
        other => other,
    }
}

fn family_provider(key: &str) -> Option<&'static str> {
    offline_families()
        .families
        .iter()
        .find(|f| f.family == key)
        .map(|f| f.provider.as_str())
}

pub fn is_family(selection: &Value) -> bool {
    selection["model"]
        .as_str()
        .and_then(family_provider)
        .is_some()
}

/// Pin a fresh selection in place, keeping the instance and every option.
pub fn pin_selection(listing: &[Value], selection: &mut Value) -> Result<(), &'static str> {
    if !is_family(selection) {
        return Ok(());
    }
    let instance = selection["instanceId"]
        .as_str()
        .or_else(|| selection["provider"].as_str());
    let provider = listing
        .iter()
        .find(|p| instance.is_some() && p["instanceId"].as_str() == instance)
        .ok_or("The selected provider instance is unavailable.")?;
    let id = resolve_family(provider, selection["model"].as_str().unwrap_or_default())?;
    selection["model"] = json!(id);
    Ok(())
}

/// Resolve only a family request. Concrete selections, including historical
/// ones which are no longer listed, pass through unchanged.
pub fn resolve_family<'a>(
    provider: &'a Value,
    requested: &'a str,
) -> Result<&'a str, &'static str> {
    let Some(owner) = family_provider(requested) else {
        return Ok(requested);
    };
    if provider_name(provider["driver"].as_str().unwrap_or_default()) == owner
        && provider["enabled"] != false
        && provider["installed"] != false
        && provider["status"] == "ready"
        && let Some(id) = provider["models"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|m| {
                m["isLegacy"] != true
                    && m["isCustom"] != true
                    && m["capabilities"]["family"]["key"] == requested
            })
            .and_then(|m| m["slug"].as_str())
    {
        return Ok(id);
    }
    Err("This model family is unavailable on the selected provider instance.")
}

fn version(model: &OrbitCatalogModel) -> Vec<u32> {
    model
        .version
        .iter()
        .flat_map(|v| v.split('.'))
        .filter_map(|s| s.parse().ok())
        .collect()
}

/// Validate references and the published policy. Membership comes exclusively
/// from the Hub, never from matching local model names or aliases.
pub fn valid_catalog(catalog: &OrbitModelCatalog) -> bool {
    let id_ok = |id: &str| {
        (1..=256).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.:/[]".contains(&b))
    };
    let text_ok =
        |s: &str| !s.trim().is_empty() && s.len() <= 512 && !s.chars().any(char::is_control);
    let mut keys = HashSet::new();
    let mut ids = HashSet::new();
    if catalog.schema_version != 1
        || catalog.revision == 0
        || !catalog.families.iter().all(|f| {
            family_provider(&f.family) == Some(&f.provider)
                && keys.insert(&f.family)
                && text_ok(&f.label)
                && f.pin.as_deref().is_none_or(id_ok)
        })
    {
        return false;
    }
    for m in &catalog.models {
        if !ids.insert((&m.provider, &m.id))
            || !id_ok(&m.id)
            || !id_ok(&m.provider)
            || m.display_name.as_deref().is_some_and(|s| !text_ok(s))
            || m.effort_levels.as_ref().is_some_and(|levels| {
                let mut seen = HashSet::new();
                !(1..=16).contains(&levels.len())
                    || !levels.iter().all(|level| {
                        (1..=32).contains(&level.len())
                            && level.bytes().all(|b| {
                                b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b)
                            })
                            && seen.insert(level)
                    })
            })
            || m.context_window == Some(0)
            || m.version.as_ref().is_some_and(|v| {
                v.len() > 256
                    || !v.split('.').all(|s| {
                        (1..=3).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
                    })
            })
        {
            return false;
        }
        match &m.family {
            Some(key)
                if keys.contains(key)
                    && family_provider(key) == Some(&m.provider)
                    && family_provider(&m.id).is_none() => {}
            None if m.legacy => {}
            _ => return false,
        }
    }
    catalog.families.iter().all(|f| {
        let members = catalog
            .models
            .iter()
            .filter(|m| m.family.as_ref() == Some(&f.family));
        let latest = members.clone().find(|m| Some(&m.id) == f.latest.as_ref());
        let target = f.pin.as_ref().or(f.latest.as_ref());
        let effective = members.clone().find(|m| Some(&m.id) == target);
        latest.map(|m| &m.id) == f.latest.as_ref()
            && latest.map(version) == members.clone().map(version).max()
            && (latest.is_some() || f.pin.is_some())
            && effective.map(|m| &m.id) == f.effective.as_ref()
            && members
                .clone()
                .all(|m| m.legacy == (Some(&m.id) != f.effective.as_ref()))
    })
}

#[derive(Debug)]
pub struct Snapshot {
    pub manifest: Value,
    pub catalog: Option<OrbitModelCatalog>,
}

/// Providers share one immutable snapshot. A probe retains its raw discovery
/// so a new policy can be applied immediately, even during another probe.
#[derive(Clone, Debug, Default)]
pub struct LiveManifest(Arc<RwLock<Option<Arc<Snapshot>>>>);

impl LiveManifest {
    pub fn set(&self, manifest: Value) {
        self.replace(manifest, None);
    }

    pub fn replace(&self, manifest: Value, catalog: Option<OrbitModelCatalog>) {
        let mut current = self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *current = Some(Arc::new(Snapshot { manifest, catalog }));
    }

    pub fn snapshot(&self) -> Option<Arc<Snapshot>> {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn provider_catalog(&self, driver: &str) -> Option<Option<Value>> {
        Some(
            self.snapshot()?
                .manifest
                .get("providers")
                .and_then(|providers| providers.get(driver))
                .cloned(),
        )
    }

    /// Intersect concrete CLI rows with one Hub snapshot. No catalog row can
    /// manufacture CLI support, or replace a local option descriptor.
    pub fn classify(&self, mut entry: Value) -> Value {
        if let Some(snapshot) = self.snapshot()
            && let Some(catalog) = &snapshot.catalog
        {
            classify(&mut entry, catalog);
        }
        entry
    }
}

/// Grok has no bundled model list. Use the CLI's preferred native model
/// for the offline family, keeping the other rows available for search.
fn offline_grok_default(models: &[Value]) -> Option<OrbitCatalogModel> {
    // The local provider owns its default, including unversioned CLI
    // releases. Parse a version only for display, never to rank CLI rows.
    let row = models
        .iter()
        .filter(|row| row["isCustom"] != true && row["isLegacy"] != true)
        .filter(|row| {
            row["slug"]
                .as_str()
                .is_some_and(|id| !id.trim().is_empty() && family_provider(id).is_none())
        })
        .min_by_key(|row| row["isDefault"] != true)?;
    let id = row["slug"].as_str()?;
    let version = id.strip_prefix("grok-").filter(|v| {
        v.split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    });
    Some(OrbitCatalogModel {
        provider: "grok".into(),
        id: id.into(),
        family: Some("grok".into()),
        version: version.map(str::to_owned),
        display_name: row["name"].as_str().map(str::to_owned),
        effort_levels: None,
        context_window: None,
        legacy: false,
    })
}

fn classify(entry: &mut Value, catalog: &OrbitModelCatalog) {
    let driver = entry["driver"].as_str().unwrap_or_default();
    let provider = provider_name(driver);
    let ready =
        entry["enabled"] != false && entry["installed"] != false && entry["status"] == "ready";
    let mut members: HashMap<_, _> = catalog
        .models
        .iter()
        .filter(|m| m.provider == provider && m.family.is_some())
        .map(|m| (m.id.as_str(), m))
        .collect();
    let families: HashMap<_, _> = catalog
        .families
        .iter()
        .filter(|f| f.provider == provider)
        .map(|f| (f.family.as_str(), f))
        .collect();
    let use_grok_cli = ready && catalog.revision == 0 && provider == "grok" && members.is_empty();
    let Some(models) = entry["models"].as_array_mut() else {
        return;
    };
    let mut seen = HashSet::new();
    models.retain(|m| {
        m["slug"]
            .as_str()
            .is_some_and(|id| seen.insert(id.to_owned()))
    });
    let mut chosen = HashMap::new();
    // Revision zero is local only. A live policy always wins, including
    // an omitted family or a pin the CLI cannot satisfy.
    let grok = if use_grok_cli {
        offline_grok_default(models)
    } else {
        None
    };
    if let (Some(model), Some(family)) = (&grok, families.get("grok")) {
        members.insert(model.id.as_str(), model);
        chosen.insert(&family.family, model);
    }
    for row in models.iter().filter(|m| ready && m["isCustom"] != true) {
        let Some(member) = row["slug"].as_str().and_then(|id| members.get(id)).copied() else {
            continue;
        };
        let Some(f) = member.family.as_deref().and_then(|k| families.get(k)) else {
            continue;
        };
        if f.effective.is_none() || f.pin.as_ref().is_some_and(|pin| pin != &member.id) {
            continue;
        }
        let best = chosen.entry(&f.family).or_insert(member);
        if !member.legacy || version(member) > version(best) {
            *best = member;
        }
    }
    // A provider preference follows the family when its release changes.
    let preferred = models
        .iter()
        .find(|row| row["isDefault"] == true)
        .and_then(|row| members.get(row["slug"].as_str()?))
        .and_then(|member| member.family.as_ref());
    let mut default = None;
    for row in models.iter_mut() {
        if let Some(fields) = row["capabilities"].as_object_mut() {
            fields.remove("family");
        }
        if let Some(fields) = row.as_object_mut() {
            fields.remove("isDefault");
        }
        row["isLegacy"] = json!(true);
        let Some(member) = row["slug"].as_str().and_then(|id| members.get(id)) else {
            continue;
        };
        let Some(f) = member.family.as_deref().and_then(|k| families.get(k)) else {
            continue;
        };
        let selected = chosen
            .get(&f.family)
            .is_some_and(|best| best.id == member.id);
        let latest = f.latest.as_deref().and_then(|id| members.get(id));
        let family = ProviderModelFamily {
            key: f.family.clone(),
            label: f.label.clone(),
            version: member.version.clone(),
            newer_version: latest
                .filter(|latest| selected && f.pin.is_none() && version(latest) > version(member))
                .and_then(|m| m.version.clone()),
        };
        if !row["capabilities"].is_object() {
            row["capabilities"] = json!({});
        }
        row["capabilities"]["family"] = to_json(&family);
        if selected {
            row["isLegacy"] = json!(false);
            if default.is_none() || preferred == Some(&f.family) {
                default = Some(&member.id);
            }
        }
    }
    if let Some(id) = default
        && let Some(row) = models.iter_mut().find(|m| m["slug"] == id.as_str())
    {
        row["isDefault"] = json!(true);
    }
}

/// Tells the config streams that a provider entry changed (T3's `ProviderRegistry.streamChanges`).
/// The server listens; a provider notifies when its entry changes outside a probe the server
/// awaits, such as a sign-in that ended while a session started. Cheap to clone.
#[derive(Clone, Debug)]
pub struct StatusNotifier(Arc<tokio::sync::watch::Sender<u64>>);

impl Default for StatusNotifier {
    fn default() -> Self {
        Self(Arc::new(tokio::sync::watch::channel(0).0))
    }
}

impl StatusNotifier {
    pub fn notify(&self) {
        self.0
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.0.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn clones_share_the_manifest() {
        let live = LiveManifest::default();
        assert_eq!(live.provider_catalog("codex"), None);
        let reader = live.clone();
        live.set(json!({"providers": {"codex": {"models": []}}}));
        assert_eq!(
            reader.provider_catalog("codex"),
            Some(Some(json!({"models": []})))
        );
        assert_eq!(reader.provider_catalog("antigravity"), Some(None));
    }
}
