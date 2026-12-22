//! Public model metadata. Only this projection may be published on the catalog key.

use std::collections::BTreeMap;

use orbit_extension::{Host, HostResult, Refusal};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{aliases, api, snapshot::Snapshot};

const FAMILIES: &[(&str, &[&str])] = &[
    ("claude", &["fable", "opus", "sonnet", "haiku"]),
    ("codex", &["astra", "sol", "terra", "luna"]),
    ("antigravity", &["neon", "carbon", "helium"]),
    ("grok", &["grok"]),
];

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

impl Catalog {
    pub(crate) fn project(snapshot: &Snapshot) -> Self {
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
        let mut latest = BTreeMap::new();
        // BTreeMap visits versions in numeric component order, highest last.
        for ((provider, family, _), (_, index)) in releases {
            models[index].family = Some(family.to_owned());
            latest.insert((provider, family), index);
        }
        let families = latest
            .into_iter()
            .map(|((provider, family), index)| {
                models[index].legacy = false;
                Selection::new(provider, family, Some(models[index].id.clone()))
            })
            .collect();
        models.sort_by(|a, b| (&a.provider, &a.id).cmp(&(&b.provider, &b.id)));
        Self {
            families,
            models,
            ..Self::default()
        }
    }

    fn set(&mut self, provider: &str, family: &str, pin: Option<&str>) {
        let index = self.families.binary_search_by(|f| {
            (f.provider.as_str(), f.family.as_str()).cmp(&(provider, family))
        });
        let index = match index {
            Ok(i) => i,
            Err(i) if pin.is_some() => {
                self.families
                    .insert(i, Selection::new(provider, family, None));
                i
            }
            Err(_) => return,
        };
        let row = &mut self.families[index];
        if row.latest.is_none() && pin.is_none() {
            self.families.remove(index);
            return;
        }
        row.pin = pin.map(str::to_owned);
        let selected = pin.or(row.latest.as_deref());
        row.effective = None;
        for model in &mut self.models {
            if model.provider == provider && model.family.as_deref() == Some(family) {
                model.legacy = selected != Some(model.id.as_str());
                if !model.legacy {
                    row.effective = Some(model.id.clone());
                }
            }
        }
    }

    pub(crate) fn refresh(&mut self, previous: &Self) -> HostResult<()> {
        for row in &previous.families {
            if let Some(pin) = &row.pin {
                self.set(&row.provider, &row.family, Some(pin));
            }
        }
        self.revision = previous.revision;
        if self != previous {
            self.advance()?;
        }
        Ok(())
    }

    fn advance(&mut self) -> HostResult<()> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or_else(crate::snapshot::unavailable)?;
        Ok(())
    }

    pub(crate) fn change(&mut self, pin: &Pin) -> HostResult<bool> {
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
        let current = self
            .family(&pin.provider, &pin.family)
            .and_then(|f| f.pin.as_ref());
        if current == pin.model.as_ref() {
            return Ok(false);
        }
        self.advance()?;
        self.set(&pin.provider, &pin.family, pin.model.as_deref());
        Ok(true)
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
