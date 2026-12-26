//! What the server shares with its providers: [`LiveManifest`], the Hub's model catalog as the
//! server received it last, and [`StatusNotifier`], how a provider reports that its entry
//! changed.
//!
//! The catalog decides which models exist, with their effort levels and context size. A CLI's
//! own report decides which release a family name may pick. No model is listed in this code.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use conn_contract::{
    OrbitCatalogModel, OrbitModelCatalog, OrbitModelFamily, ProviderModelFamily, to_json,
};
use serde_json::{Value, json};

/// The key of a classified entry that names every family of the catalog, whatever its
/// provider. The engine and `/mcp` read it, so a family with no row is refused as a family
/// and never reaches a CLI as a model name.
const FAMILIES: &str = "modelFamilies";

fn provider_name(driver: &str) -> &str {
    match driver {
        "claudeAgent" => "claude",
        other => other,
    }
}

fn reserves(entry: &Value, name: &str) -> bool {
    entry[FAMILIES]
        .as_array()
        .is_some_and(|keys| keys.iter().any(|key| key == name))
}

/// Whether `selection` names a family of the catalog that `listing` was classified with.
pub fn is_family(listing: &[Value], selection: &Value) -> bool {
    selection["model"]
        .as_str()
        .is_some_and(|name| listing.iter().any(|entry| reserves(entry, name)))
}

/// Pin a fresh selection in place, keeping the instance and every option.
pub fn pin_selection(listing: &[Value], selection: &mut Value) -> Result<(), &'static str> {
    if !is_family(listing, selection) {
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
    if !reserves(provider, requested) {
        return Ok(requested);
    }
    if provider["enabled"] != false
        && provider["installed"] != false
        && provider["status"] == "ready"
        && let Some(id) = provider["models"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|m| m["isLegacy"] != true && m["capabilities"]["family"]["key"] == requested)
            .and_then(|m| m["slug"].as_str())
    {
        return Ok(id);
    }
    Err("This model family is unavailable on the selected provider instance.")
}

/// The model an entry's instance runs when nothing names one: its default, else its first.
pub fn default_model(entry: &Value) -> Option<&str> {
    let models = entry["models"].as_array()?;
    models
        .iter()
        .find(|m| m["isDefault"] == true)
        .or_else(|| models.first())?["slug"]
        .as_str()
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
    // Each family key belongs to one provider.
    let mut owners = HashMap::new();
    let mut ids = HashSet::new();
    if catalog.schema_version != 1
        || catalog.revision == 0
        || !catalog.families.iter().all(|f| {
            id_ok(&f.family)
                && id_ok(&f.provider)
                && owners.insert(&f.family, &f.provider).is_none()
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
            || owners.contains_key(&m.id)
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
            Some(key) if owners.get(key) == Some(&&m.provider) => {}
            None if m.legacy => {}
            _ => return false,
        }
    }
    catalog.families.iter().all(|f| {
        let members = catalog
            .models
            .iter()
            .filter(|m| m.family.as_ref() == Some(&f.family));
        let member = |id: &Option<String>| members.clone().find(|m| Some(&m.id) == id.as_ref());
        let latest_ok = match member(&f.latest) {
            Some(latest) => Some(version(latest)) == members.clone().map(version).max(),
            None => f.latest.is_none() && f.effective.is_none(),
        };
        // A pin is the effective version whenever it is offered. Without a pin the Hub may
        // hold the family on an older version, or on none until it releases one.
        let effective = member(&f.effective).map(|m| &m.id);
        latest_ok
            && effective == f.effective.as_ref()
            && (f.pin.is_none() || effective == member(&f.pin).map(|m| &m.id))
            && members
                .clone()
                .all(|m| m.legacy == (Some(&m.id) != f.effective.as_ref()))
    })
}

/// The catalog the server received last, shared by every provider; `None` until one arrives.
/// A probe retains its raw discovery, so a new catalog applies at once, even during a probe.
#[derive(Clone, Debug, Default)]
pub struct LiveManifest(Arc<RwLock<Option<Arc<OrbitModelCatalog>>>>);

impl LiveManifest {
    pub fn replace(&self, catalog: OrbitModelCatalog) {
        *self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(catalog));
    }

    pub fn catalog(&self) -> Option<Arc<OrbitModelCatalog>> {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The Hub's entry for the exact ID `id` on `driver`.
    pub fn model(&self, driver: &str, id: &str) -> Option<OrbitCatalogModel> {
        self.catalog()?
            .models
            .iter()
            .find(|m| m.provider == provider_name(driver) && m.id == id)
            .cloned()
    }

    /// The instance's own models with the catalog's applied: every catalog model of the
    /// provider is listed, with the Hub's effort levels, and each family marks the one row it
    /// resolves to. Without a catalog the entry stays what the CLI reported.
    pub fn classify(&self, mut entry: Value) -> Value {
        if let Some(catalog) = self.catalog() {
            classify(&mut entry, &catalog);
        }
        entry
    }
}

/// How clients show an effort level.
pub fn effort_label(level: &str) -> &str {
    match level {
        "none" => "None",
        "minimal" => "Minimal",
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" => "Extra High",
        "max" => "Max",
        "ultra" => "Ultra",
        "persistent" => "Persistent",
        other => other,
    }
}

/// The effort select of a provider's models, without its choices. Antigravity names its own
/// option, for each model by itself. A model it does not report takes the ID of one it does.
fn effort_select(provider: &str, rows: &[Value]) -> Option<Value> {
    Some(match provider {
        "claude" => json!({"id": "effort", "label": "Reasoning", "type": "select"}),
        "codex" | "grok" => {
            json!({"id": "reasoningEffort", "label": "Reasoning", "type": "select"})
        }
        "antigravity" => {
            let reported = rows
                .iter()
                .filter_map(|row| row["capabilities"]["optionDescriptors"].as_array())
                .flatten()
                .find(|d| d["role"] == "reasoning")
                .map(|d| (d["id"].clone(), d["label"].clone()));
            let (id, label) =
                reported.unwrap_or_else(|| (json!("thought_level"), json!("Thinking Level")));
            json!({"id": id, "label": label, "type": "select", "role": "reasoning"})
        }
        _ => return None,
    })
}

/// Gives `row` exactly `levels`, in its own effort select, else in `select`. A provider that
/// marks that select with a role is matched by it, as the ID can differ per model. A choice the
/// CLI described keeps its label and default mark.
fn set_effort(row: &mut Value, levels: &[String], select: &Value) {
    if !row["capabilities"]["optionDescriptors"].is_array() {
        row["capabilities"] = json!({"optionDescriptors": []});
    }
    let Some(descriptors) = row["capabilities"]["optionDescriptors"].as_array_mut() else {
        return;
    };
    let at = descriptors.iter().position(|d| {
        let own = match select.get("role") {
            Some(role) => d["role"] == *role,
            None => d["id"] == select["id"],
        };
        own && d["type"] == "select"
    });
    let mut effort = at.map_or_else(|| select.clone(), |at| descriptors.remove(at));
    let known = effort["options"].take();
    effort["options"] = levels
        .iter()
        .map(|level| {
            known
                .as_array()
                .and_then(|known| known.iter().find(|o| o["id"] == level.as_str()))
                .cloned()
                .unwrap_or_else(|| json!({"id": level, "label": effort_label(level)}))
        })
        .collect();
    if !levels
        .iter()
        .any(|level| effort["currentValue"] == level.as_str())
        && let Some(fields) = effort.as_object_mut()
    {
        fields.remove("currentValue");
    }
    descriptors.insert(at.unwrap_or(0), effort);
}

/// The model a family name runs: the effective version, else the newest older one the CLI
/// reports. A pin is never replaced, and nothing newer than the effective version is picked.
/// Every CLI's report counts as it is: Claude Code names only its newest release per family, so
/// a family held or pinned below that release is refused there, and its exact ID still runs.
fn choose<'a>(
    family: &OrbitModelFamily,
    members: &[&'a OrbitCatalogModel],
    reported: &HashSet<String>,
) -> Option<&'a OrbitCatalogModel> {
    let own = members
        .iter()
        .copied()
        .filter(|m| m.family.as_ref() == Some(&family.family));
    let effective = own
        .clone()
        .find(|m| Some(&m.id) == family.effective.as_ref())?;
    if reported.contains(&effective.id) {
        return Some(effective);
    }
    if family.pin.is_some() {
        return None;
    }
    own.filter(|m| reported.contains(&m.id) && version(m) < version(effective))
        .max_by_key(|m| version(m))
}

fn classify(entry: &mut Value, catalog: &OrbitModelCatalog) {
    entry[FAMILIES] = catalog.families.iter().map(|f| f.family.as_str()).collect();
    let provider = provider_name(entry["driver"].as_str().unwrap_or_default()).to_owned();
    let ready =
        entry["enabled"] != false && entry["installed"] != false && entry["status"] == "ready";
    let models: Vec<&OrbitCatalogModel> = catalog
        .models
        .iter()
        .filter(|m| m.provider == provider)
        .collect();
    let families: HashMap<&str, &OrbitModelFamily> = catalog
        .families
        .iter()
        .filter(|f| f.provider == provider)
        .map(|f| (f.family.as_str(), f))
        .collect();
    let Some(rows) = entry["models"].as_array_mut() else {
        return;
    };
    let mut seen = HashSet::new();
    rows.retain(|m| {
        m["slug"]
            .as_str()
            .is_some_and(|id| seen.insert(id.to_owned()))
    });
    let reported: HashSet<String> = rows
        .iter()
        .filter(|row| row["isCustom"] != true)
        .filter_map(|row| row["slug"].as_str().map(str::to_owned))
        .collect();
    let select = effort_select(&provider, rows);
    for model in &models {
        if !seen.contains(&model.id) {
            rows.push(json!({"slug": model.id, "name": model.id,
                "capabilities": {"optionDescriptors": []}}));
        }
        let Some(row) = rows.iter_mut().find(|row| row["slug"] == model.id.as_str()) else {
            continue;
        };
        // A custom entry for a model the Hub lists only renames it: the options it declares are
        // not what the CLI reports.
        if row["isCustom"] == true {
            row["capabilities"] = json!({"optionDescriptors": []});
        }
        row["isCustom"] = json!(false);
        if row["name"] == model.id.as_str()
            && let Some(name) = &model.display_name
        {
            row["name"] = json!(name);
        }
        if let (Some(levels), Some(select)) = (&model.effort_levels, &select) {
            set_effort(row, levels, select);
        }
    }
    let members: HashMap<&str, &OrbitCatalogModel> = models
        .iter()
        .filter(|m| m.family.is_some())
        .map(|m| (m.id.as_str(), *m))
        .collect();
    let chosen: HashMap<&str, &OrbitCatalogModel> = families
        .iter()
        .filter(|_| ready)
        .filter_map(|(key, family)| Some((*key, choose(family, &models, &reported)?)))
        .collect();
    // A provider preference follows the family when its release changes.
    // Its own alias names the family of a release the Hub does not list yet.
    let preferred = rows
        .iter()
        .find(|row| row["isDefault"] == true)
        .and_then(|row| {
            let member = row["slug"].as_str().and_then(|id| members.get(id));
            let family = member.and_then(|m| m.family.as_deref()).or_else(|| {
                let mut aliases = row["aliases"].as_array()?.iter().filter_map(Value::as_str);
                aliases.find(|alias| families.contains_key(alias))
            })?;
            families.get(family)
        });
    let mut default = None;
    for row in rows.iter_mut() {
        if let Some(fields) = row["capabilities"].as_object_mut() {
            fields.remove("family");
        }
        // A CLI's own family alias names its newest release. Here it follows the family.
        if let Some(aliases) = row.get_mut("aliases").and_then(Value::as_array_mut) {
            aliases.retain(|alias| {
                !alias
                    .as_str()
                    .is_some_and(|alias| families.contains_key(alias))
            });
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
            .get(f.family.as_str())
            .is_some_and(|best| best.id == member.id);
        let family = ProviderModelFamily {
            key: f.family.clone(),
            label: f.label.clone(),
            version: member.version.clone(),
            newer_version: f
                .effective
                .as_deref()
                .filter(|id| selected && *id != member.id)
                .and_then(|id| members.get(id)?.version.clone()),
        };
        if !row["capabilities"].is_object() {
            row["capabilities"] = json!({});
        }
        row["capabilities"]["family"] = to_json(&family);
        if selected {
            row["isLegacy"] = json!(false);
            match row.get_mut("aliases").and_then(Value::as_array_mut) {
                Some(aliases) => aliases.push(json!(f.family)),
                None => row["aliases"] = json!([f.family]),
            }
            if default.is_none() || preferred == Some(f) {
                default = Some(&member.id);
            }
        }
    }
    if let Some(id) = default
        && let Some(row) = rows.iter_mut().find(|m| m["slug"] == id.as_str())
    {
        row["isDefault"] = json!(true);
    }
}

/// Tells the config streams that a provider entry changed (upstream's `ProviderRegistry.streamChanges`).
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

    fn fixture(case: &str) -> OrbitModelCatalog {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../../../contracts/ai-router-models.json"
        ))
        .unwrap();
        serde_json::from_value(fixture[case]["answer"]["catalog"].clone()).unwrap()
    }

    /// One family with the offered `versions` (oldest first) and what the Hub set for it.
    fn family(
        (provider, key, id): (&str, &str, &str),
        versions: &[&str],
        effective: Option<&str>,
        pin: Option<&str>,
    ) -> OrbitModelCatalog {
        let id = |version: &str| {
            let version = if provider == "claude" {
                version.replace('.', "-")
            } else {
                version.to_owned()
            };
            id.replace('*', &version)
        };
        let models: Vec<Value> = versions
            .iter()
            .map(|v| {
                json!({"provider": provider, "id": id(v), "family": key, "version": v,
                    "display_name": format!("Named {v}"), "effort_levels": ["low", "xhigh"],
                    "legacy": Some(*v) != effective})
            })
            .collect();
        serde_json::from_value(json!({"schema_version": 1, "revision": 3, "models": models,
            "families": [{"provider": provider, "family": key, "label": "Label",
                "latest": versions.last().map(|v| id(v)), "effective": effective.map(id),
                "pin": pin.map(id)}]}))
        .unwrap()
    }

    const ASTRA: (&str, &str, &str) = ("codex", "astra", "gpt-*-astra");
    const OPUS: (&str, &str, &str) = ("claude", "opus", "claude-opus-*");

    fn listed(catalog: OrbitModelCatalog, driver: &str, reported: &[&str]) -> Value {
        assert!(valid_catalog(&catalog), "{catalog:?}");
        let live = LiveManifest::default();
        live.replace(catalog);
        let rows: Vec<Value> = reported
            .iter()
            .map(|id| json!({"slug": id, "name": id, "isCustom": false, "capabilities": null}))
            .collect();
        live.classify(
            json!({"instanceId": "work", "driver": driver, "status": "ready",
            "enabled": true, "installed": true, "models": rows}),
        )
    }

    fn row<'a>(entry: &'a Value, id: &str) -> &'a Value {
        entry["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["slug"] == id)
            .unwrap_or_else(|| panic!("{id} is not in {entry}"))
    }

    #[test]
    fn a_family_runs_the_effective_version_or_the_newest_older_one_reported() {
        let versions = ["6", "6.3", "6.10"];
        // Held on 6.3 without a pin, although 6.10 is offered.
        let held = || family(ASTRA, &versions, Some("6.3"), None);
        let both = listed(held(), "codex", &["gpt-6.3-astra", "gpt-6.10-astra"]);
        assert_eq!(resolve_family(&both, "astra"), Ok("gpt-6.3-astra"));
        assert!(
            row(&both, "gpt-6.3-astra")["capabilities"]["family"]
                .get("newerVersion")
                .is_none(),
            "nothing to update to"
        );
        assert_eq!(row(&both, "gpt-6.10-astra")["isLegacy"], true);

        let old = listed(held(), "codex", &["gpt-6-astra", "gpt-6.10-astra"]);
        assert_eq!(resolve_family(&old, "astra"), Ok("gpt-6-astra"));
        assert_eq!(
            row(&old, "gpt-6-astra")["capabilities"]["family"]["newerVersion"],
            "6.3"
        );
        let newer = listed(held(), "codex", &["gpt-6.10-astra"]);
        assert!(resolve_family(&newer, "astra").is_err());

        let pinned = family(ASTRA, &versions, Some("6.3"), Some("6.3"));
        let lagging = listed(pinned, "codex", &["gpt-6-astra"]);
        assert!(resolve_family(&lagging, "astra").is_err());
        assert_eq!(
            resolve_family(&lagging, "gpt-6.3-astra"),
            Ok("gpt-6.3-astra")
        );
    }

    /// Claude Code 2.1.355 reports only the newest release of each family.
    #[test]
    fn a_claude_family_needs_the_effective_version_in_the_report() {
        let versions = ["5", "5.5", "5.6"];
        for pin in [None, Some("5.5")] {
            let entry = listed(
                family(OPUS, &versions, Some("5.5"), pin),
                "claudeAgent",
                &["claude-opus-5-6"],
            );
            assert!(resolve_family(&entry, "opus").is_err(), "{pin:?}");
            assert_eq!(
                resolve_family(&entry, "claude-opus-5-5"),
                Ok("claude-opus-5-5")
            );
        }
        // An older CLI keeps to what it reports.
        let entry = listed(
            family(OPUS, &versions, Some("5.6"), None),
            "claudeAgent",
            &["claude-opus-5-5"],
        );
        assert_eq!(resolve_family(&entry, "opus"), Ok("claude-opus-5-5"));
        assert_eq!(
            row(&entry, "claude-opus-5-5")["capabilities"]["family"]["newerVersion"],
            "5.6"
        );
    }

    #[test]
    fn an_unreleased_family_is_refused_and_the_rest_of_the_catalog_applies() {
        let mut catalog = family(ASTRA, &["6.3"], None, None);
        let sol = family(("codex", "sol", "gpt-*-sol"), &["6.1"], Some("6.1"), None);
        catalog.families.extend(sol.families);
        catalog.models.extend(sol.models);
        // Not offered at all yet, so no row carries this key.
        let mut terra = catalog.families[0].clone();
        terra.family = "terra".into();
        terra.latest = None;
        catalog.families.push(terra);
        let entry = listed(catalog, "codex", &["gpt-6.3-astra", "gpt-6.1-sol"]);
        assert_eq!(resolve_family(&entry, "sol"), Ok("gpt-6.1-sol"));
        assert_eq!(resolve_family(&entry, "gpt-6.3-astra"), Ok("gpt-6.3-astra"));
        for key in ["astra", "terra"] {
            assert!(resolve_family(&entry, key).is_err(), "{key}");
            let mut selection = json!({"instanceId": "work", "model": key});
            assert!(pin_selection(std::slice::from_ref(&entry), &mut selection).is_err());
            assert_eq!(selection["model"], key);
        }
    }

    #[test]
    fn catalogs_with_broken_references_are_refused() {
        let good = || family(ASTRA, &["6", "6.3"], Some("6"), None);
        assert!(valid_catalog(&good()));
        let broken = |change: fn(&mut OrbitModelCatalog)| {
            let mut catalog = good();
            change(&mut catalog);
            !valid_catalog(&catalog)
        };
        assert!(broken(|c| c.families[0].latest = Some("gpt-6-astra".into())));
        assert!(broken(|c| c.families[0].latest = None));
        assert!(broken(
            |c| c.families[0].effective = Some("gpt-7-astra".into())
        ));
        assert!(
            broken(|c| c.families[0].effective = None),
            "a row stays current"
        );
        assert!(broken(|c| c.families[0].pin = Some("gpt-6.3-astra".into())));
        assert!(broken(|c| c.families[0].family = "sol".into()));
        assert!(broken(|c| c.models[0].id = "astra".into()));
        assert!(broken(|c| c.models[1].legacy = false));
        for case in ["list", "pin", "unavailable", "clear"] {
            assert!(valid_catalog(&fixture(case)), "{case}");
        }
    }

    /// Antigravity names the thinking option for each model by itself: a model keeps its own
    /// select, with the Hub's levels. Only one that reports none takes another model's ID.
    #[test]
    fn an_antigravity_model_keeps_its_own_thinking_option() {
        let thinking = |id: &str, label: &str| {
            json!({"optionDescriptors": [{"id": id, "label": label, "type": "select",
                "role": "reasoning", "currentValue": "low",
                "options": [{"id": "low", "label": "Light"}]}]})
        };
        let models: Vec<Value> = ["a", "b", "hub-only"]
            .iter()
            .map(|id| {
                json!({"provider": "antigravity", "id": id, "legacy": true,
                    "effort_levels": ["low", "xhigh"]})
            })
            .collect();
        let live = LiveManifest::default();
        live.replace(
            serde_json::from_value(json!({"schema_version": 1, "revision": 1,
                "families": [], "models": models}))
            .unwrap(),
        );
        let entry = live.classify(json!({"driver": "antigravity", "status": "ready", "models": [
            {"slug": "a", "name": "A", "capabilities": thinking("thought_level", "Thinking Level")},
            {"slug": "b", "name": "B", "capabilities": thinking("thinking_level", "Depth")},
        ]}));
        for (slug, id, label, low) in [
            ("a", "thought_level", "Thinking Level", "Light"),
            ("b", "thinking_level", "Depth", "Light"),
            ("hub-only", "thought_level", "Thinking Level", "Low"),
        ] {
            let descriptors = &row(&entry, slug)["capabilities"]["optionDescriptors"];
            assert_eq!(descriptors.as_array().unwrap().len(), 1, "{descriptors}");
            assert_eq!(descriptors[0]["id"], id);
            assert_eq!(descriptors[0]["label"], label);
            assert_eq!(
                descriptors[0]["options"],
                json!([{"id": "low", "label": low}, {"id": "xhigh", "label": "Extra High"}])
            );
        }
    }

    #[test]
    fn the_hub_adds_models_and_sets_their_effort_levels() {
        let live = LiveManifest::default();
        let entry = json!({"driver": "codex", "status": "ready", "models": [
            {"slug": "gpt-6.3-astra", "name": "GPT-6.3-Astra", "isCustom": false,
             "capabilities": {"optionDescriptors": [
                {"id": "reasoningEffort", "label": "Reasoning", "type": "select",
                 "currentValue": "low", "options": [
                    {"id": "low", "label": "Light", "isDefault": true},
                    {"id": "persistent", "label": "Persistent"}]},
                {"id": "serviceTier", "type": "select", "options": []}]}},
            {"slug": "cli-only", "name": "CLI only", "isCustom": false, "capabilities": null},
            {"slug": "gpt-6.10-astra", "name": "Mine", "isCustom": true, "capabilities": {
                "optionDescriptors": [{"id": "declared", "type": "boolean"}]}},
            {"slug": "own", "name": "Own", "isCustom": true, "capabilities": {
                "optionDescriptors": [{"id": "declared", "type": "boolean"}]}},
        ]});
        assert_eq!(live.classify(entry.clone()), entry, "no catalog yet");
        live.replace(fixture("list"));
        let entry = live.classify(entry);
        let descriptors = &row(&entry, "gpt-6.3-astra")["capabilities"]["optionDescriptors"];
        assert_eq!(descriptors[0]["currentValue"], "low");
        assert_eq!(
            descriptors[0]["options"],
            json!([{"id": "low", "label": "Light", "isDefault": true},
                {"id": "medium", "label": "Medium"}, {"id": "high", "label": "High"},
                {"id": "xhigh", "label": "Extra High"}])
        );
        assert_eq!(descriptors[1]["id"], "serviceTier");
        assert_eq!(row(&entry, "cli-only")["isLegacy"], true);
        let renamed = row(&entry, "gpt-6.10-astra");
        assert_eq!(
            (&renamed["name"], &renamed["isCustom"]),
            (&json!("Mine"), &json!(false))
        );
        // The options a custom entry declares stay with a model only the settings name.
        let declares = |id| {
            row(&entry, id)["capabilities"]
                .to_string()
                .contains("declared")
        };
        assert!(!declares("gpt-6.10-astra") && declares("own"));
        // `astra` is on a version only the settings name, so the CLI's own report decides.
        assert_eq!(resolve_family(&entry, "astra"), Ok("gpt-6.3-astra"));
        assert_eq!(row(&entry, "gpt-image-1")["name"], "gpt-image-1");
        assert!(!entry.to_string().contains("claude-opus"), "{entry}");
    }
}
