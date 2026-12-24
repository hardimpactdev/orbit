//! Public model metadata. Only this projection may be published on the catalog key.

use std::collections::BTreeMap;

use orbit_extension::{Host, HostResult, Refusal};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    aliases, api,
    snapshot::{self, Model, Provider, Snapshot},
};

// Core YAML owns the family table, so an approved model names a family this catalog serves.
use orbit_core_yaml::approved::FAMILIES;

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Catalog {
    schema_version: u8,
    revision: u64,
    families: Vec<Selection>,
    models: Vec<Member>,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Selection {
    provider: String,
    family: String,
    label: String,
    latest: Option<String>,
    effective: Option<String>,
    pin: Option<String>,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Member {
    provider: String,
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    family: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    // Both come from the router's definitions and stay absent when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effort_levels: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context_window: Option<u64>,
    legacy: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pin {
    pub(crate) provider: String,
    pub(crate) family: String,
    // A missing model must never deserialize as an instruction to clear.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) model: Option<String>,
}

fn invalid(field: &str, message: &str) -> Refusal {
    Refusal::new(422, "validation.failed", "The request data is invalid.")
        .with_details(json!({(field): [message]}))
}

impl Pin {
    pub(crate) fn parse(body: &[u8]) -> HostResult<Self> {
        let malformed = || {
            invalid(
                "model",
                "Send provider, family and an explicit model ID or null.",
            )
        };
        // serde also accepts positional arrays for structs. PATCH accepts an object only.
        if !body.trim_ascii_start().starts_with(b"{") {
            return Err(malformed());
        }
        serde_json::from_slice(body).map_err(|_| malformed())
    }
}

fn curated(provider: &str, family: &str) -> bool {
    FAMILIES
        .iter()
        .any(|&(p, keys)| p == provider && keys.contains(&family))
}

/// Classify a task role without reading a live snapshot. Native providers reserve
/// bare words for family keys. Custom instances keep their opaque model IDs,
/// but cannot claim a curated key without a known provider mapping.
///
/// # Errors
/// Refuses unknown families and keys paired with the wrong Conn instance.
pub fn task_model_family(instance: &str, model: &str) -> HostResult<Option<&'static str>> {
    let provider = Provider::from_instance(instance).map(Provider::as_str);
    if let Some(&(owner, _)) = FAMILIES.iter().find(|(_, keys)| keys.contains(&model)) {
        if provider != Some(owner) {
            return Err(Refusal::new(
                422,
                "validation_failed",
                "The model family does not belong to this provider instance.",
            ));
        }
        return Ok(Some(owner));
    }
    if provider.is_some() && model.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(Refusal::new(
            422,
            "validation_failed",
            "Unknown model family. Choose a catalog family or an explicit model ID.",
        ));
    }
    Ok(None)
}

// A native ID remains public even when an account label happens to match
// part of it. Family membership still requires the correct provider and offer.
pub(crate) fn native_model_id(id: &str) -> bool {
    FAMILIES
        .iter()
        .any(|(provider, _)| release(provider, id).is_some())
}

fn numeric(raw: &str) -> Option<Vec<u32>> {
    raw.split(['.', '-'])
        .map(|s| {
            // A date is never a release component.
            if s.len() > 3 { None } else { s.parse().ok() }
        })
        .collect()
}

fn without_date(id: &str) -> &str {
    for (len, format) in [(10, "%Y-%m-%d"), (8, "%Y%m%d")] {
        if let Some((base, suffix)) = id.split_at_checked(id.len().saturating_sub(len))
            && let Some(base) = base.strip_suffix('-')
            && chrono::NaiveDate::parse_from_str(suffix, format).is_ok()
        {
            return base;
        }
    }
    id
}

// Parse only provider-native ID shapes. A display name, owner alias or substring
// containing a family name is never sufficient to admit a model.
fn release<'a>(provider: &str, id: &'a str) -> Option<(&'a str, Vec<u32>, bool)> {
    let id = without_date(id);
    let (base, variant) = match id.rsplit_once('-') {
        Some((base, "minimal" | "low" | "medium" | "high" | "xhigh" | "max")) => (base, true),
        _ => (id, false),
    };
    let base = without_date(base);
    let (key, version) = match provider {
        "claude" => {
            let tail = base.strip_prefix("claude-")?;
            let (key, v) = tail.split_once('-')?;
            if curated(provider, key) {
                (key, numeric(v)?)
            } else {
                let (v, key) = tail.rsplit_once('-')?;
                (key, numeric(v)?)
            }
        }
        "codex" | "antigravity" => {
            let prefix = if provider == "codex" {
                "gpt-"
            } else {
                "gemini-"
            };
            let tail = base.strip_prefix(prefix)?;
            match tail.rsplit_once('-') {
                Some((v, key)) => (key, numeric(v)?),
                None if provider == "antigravity" => (tail, Vec::new()),
                None => return None,
            }
        }
        "grok" => ("grok", numeric(base.strip_prefix("grok-")?)?),
        _ => return None,
    };
    curated(provider, key).then_some((key, version, variant))
}

impl Selection {
    fn new(provider: &str, family: &str, latest: Option<String>) -> Self {
        let mut label = family.to_owned();
        if let Some(first) = label.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        Self {
            provider: provider.to_owned(),
            family: family.to_owned(),
            label,
            effective: latest.clone(),
            latest,
            pin: None,
        }
    }
}

impl Default for Catalog {
    fn default() -> Self {
        Self {
            schema_version: 1,
            revision: 0,
            families: vec![],
            models: vec![],
        }
    }
}

type Pins<'a> = BTreeMap<(&'a str, &'a str), &'a str>;

impl Snapshot {
    pub(crate) fn refresh_catalog(&mut self, previous: &Catalog) -> HostResult<()> {
        self.catalog = Catalog::project(self, &previous.pins());
        self.catalog.revision = previous.revision;
        if &self.catalog != previous {
            self.catalog.advance()?;
        }
        Ok(())
    }

    pub(crate) fn change_pin(&mut self, pin: &Pin) -> HostResult<bool> {
        self.catalog.validate(pin)?;
        let mut pins = self.catalog.pins();
        let key = (pin.provider.as_str(), pin.family.as_str());
        if pins.get(&key).copied() == pin.model.as_deref() {
            return Ok(false);
        }
        if let Some(id) = &pin.model {
            pins.insert(key, id);
        } else {
            pins.remove(&key);
        }
        let mut next = Catalog::project(self, &pins);
        next.revision = self.catalog.revision;
        next.advance()?;
        self.catalog = next;
        Ok(true)
    }
}

impl Catalog {
    pub(crate) fn restore(&self, models: &mut [Model]) -> HostResult<()> {
        for row in &self.families {
            if let Some(pin) = &row.pin
                && (!snapshot::valid_id(pin)
                    || !matches!(release(&row.provider, pin), Some((key, _, false)) if key == row.family))
            {
                return Err(snapshot::unavailable());
            }
        }
        for row in models {
            if let Ok(index) = self
                .models
                .binary_search_by(|m| (&m.provider, &m.id).cmp(&(&row.provider, &row.id)))
            {
                let member = &self.models[index];
                row.display_name.clone_from(&member.display_name);
                row.effort_levels.clone_from(&member.effort_levels);
                row.context_window = member.context_window;
            }
        }
        Ok(())
    }

    fn pins(&self) -> Pins<'_> {
        self.families
            .iter()
            .filter_map(|row| {
                Some((
                    (row.provider.as_str(), row.family.as_str()),
                    row.pin.as_deref()?,
                ))
            })
            .collect()
    }

    pub(crate) fn project(snapshot: &Snapshot, pins: &Pins<'_>) -> Self {
        let mut models = Vec::new();
        // Keep one launch ID per release. Prefer undated IDs and Claude's
        // native dashed spelling over dated or dotted aliases.
        let mut releases = BTreeMap::new();
        for row in &snapshot.models {
            let provider = row.provider.as_str();
            let id = row.id.as_str();
            let mut member = Member {
                provider: provider.to_owned(),
                id: id.to_owned(),
                display_name: row.display_name.clone(),
                family: None,
                version: None,
                effort_levels: row.effort_levels.clone(),
                context_window: row.context_window,
                legacy: true,
            };
            if let Some((family, version, variant)) = release(provider, id) {
                if !version.is_empty() {
                    member.version = Some(
                        version
                            .iter()
                            .map(u32::to_string)
                            .collect::<Vec<_>>()
                            .join("."),
                    );
                }
                if !variant
                    && aliases::provider(provider)
                        .and_then(|p| snapshot.offered.get(&p))
                        .is_some_and(|ids| ids.contains(id))
                {
                    // An offered pin remains selectable even when another
                    // spelling becomes the canonical ID for this release.
                    if pins.get(&(provider, family)).copied() == Some(id) {
                        member.family = Some(family.to_owned());
                    }
                    let rank = (
                        without_date(id) != id,
                        provider == "claude" && id.contains('.'),
                        id,
                    );
                    let best = releases
                        .entry((provider, family, version))
                        .or_insert((rank, models.len()));
                    if rank < best.0 {
                        *best = (rank, models.len());
                    }
                }
            }
            models.push(member);
        }
        // A missing pin keeps its family visible even if no release is offered.
        let mut latest: BTreeMap<_, _> = pins.keys().map(|&key| (key, None)).collect();
        // BTreeMap visits versions in numeric component order, highest last.
        for ((provider, family, _), (_, index)) in releases {
            models[index].family = Some(family.to_owned());
            latest.insert((provider, family), Some(index));
        }
        let families = latest
            .into_iter()
            .map(|((provider, family), index)| {
                let latest = index.map(|i| models[i].id.clone());
                let mut row = Selection::new(provider, family, latest);
                if let Some(&pin) = pins.get(&(provider, family)) {
                    row.pin = Some(pin.to_owned());
                    row.effective = models
                        .iter_mut()
                        .find(|m| {
                            m.provider == provider
                                && m.family.as_deref() == Some(family)
                                && m.id == pin
                        })
                        .map(|member| {
                            member.legacy = false;
                            member.id.clone()
                        });
                } else if let Some(i) = index {
                    models[i].legacy = false;
                }
                row
            })
            .collect();
        models.sort_by(|a, b| (&a.provider, &a.id).cmp(&(&b.provider, &b.id)));
        Self {
            families,
            models,
            ..Self::default()
        }
    }

    fn advance(&mut self) -> HostResult<()> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or_else(crate::snapshot::unavailable)?;
        Ok(())
    }

    pub(crate) fn validate(&self, pin: &Pin) -> HostResult<()> {
        if !curated(&pin.provider, &pin.family) {
            return Err(invalid(
                "family",
                "Choose a curated family for this provider.",
            ));
        }
        if let Some(id) = &pin.model
            && !self.models.iter().any(|m| {
                m.provider == pin.provider && m.family.as_ref() == Some(&pin.family) && m.id == *id
            })
        {
            return Err(invalid(
                "model",
                "Choose an available model in this family.",
            ));
        }
        Ok(())
    }

    fn family(&self, provider: &str, family: &str) -> Option<&Selection> {
        self.families
            .iter()
            .find(|f| f.provider == provider && f.family == family)
    }
}

/// Resolves a catalog provider and family to its concrete launch ID.
/// Returns `None` for an unavailable family, including a missing pinned release.
///
/// # Errors
/// Returns the snapshot refusal when AI Router is off, unconfigured or unreadable.
pub async fn resolve_model_family(
    host: &dyn Host,
    provider: &str,
    family: &str,
) -> HostResult<Option<String>> {
    if !host.extension_enabled(crate::SLUG).await? {
        return Err(Refusal::conflict(
            "extension.disabled",
            "AI Router is disabled.",
        ));
    }
    Ok(api::read_snapshot(host)
        .await?
        .and_then(|s| s.catalog.family(provider, family)?.effective.clone()))
}

#[cfg(test)]
mod tests {
    use super::release;

    /// Each model a provider audit approved in Core YAML is a native release of its own family here.
    #[test]
    fn approved_models_are_releases_of_their_family() {
        let approved = &orbit_core_yaml::recipe().approved.models;
        assert!(!approved.is_empty());
        for (provider, models) in approved {
            for (family, id) in models {
                let parsed = release(provider, id).map(|(key, _, variant)| (key, variant));
                assert_eq!(parsed, Some((family.as_str(), false)), "{provider} {id}");
            }
        }
    }
}
