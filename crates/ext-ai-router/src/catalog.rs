//! Public model metadata. Only this projection may reach Conn.

use std::collections::BTreeMap;

use orbit_extension::{ApprovedModel, ApprovedModels, Host, HostResult, Refusal};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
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

/// The model a family runs without a pin. Kept beside the published catalog, never in it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Release {
    pub(crate) provider: String,
    pub(crate) family: String,
    pub(crate) model: String,
}

/// Each released model ID by provider, then family.
pub(crate) type Released = BTreeMap<String, BTreeMap<String, String>>;

fn invalid(field: &str, message: &str) -> Refusal {
    Refusal::new(422, "validation.failed", "The request data is invalid.")
        .with_details(json!({(field): [message]}))
}

fn parse<T: DeserializeOwned>(body: &[u8], expected: &str) -> HostResult<T> {
    // serde also accepts positional arrays for structs. Accept an object only.
    if !body.trim_ascii_start().starts_with(b"{") {
        return Err(invalid("model", expected));
    }
    serde_json::from_slice(body).map_err(|_| invalid("model", expected))
}

impl Pin {
    pub(crate) fn parse(body: &[u8]) -> HostResult<Self> {
        parse(
            body,
            "Send provider, family and an explicit model ID or null.",
        )
    }
}

impl Release {
    pub(crate) fn parse(body: &[u8]) -> HostResult<Self> {
        parse(body, "Send provider, family and an explicit model ID.")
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

pub(crate) fn without_date(id: &str) -> &str {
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

/// The model that `id` is an effort variant of.
pub(crate) fn effort_variant(id: &str) -> Option<&str> {
    match id.rsplit_once('-') {
        Some((base, "minimal" | "low" | "medium" | "high" | "xhigh" | "max")) => Some(base),
        _ => None,
    }
}

// Parse only provider-native ID shapes. A display name, owner alias or substring
// containing a family name is never sufficient to admit a model.
pub(crate) fn release<'a>(provider: &str, id: &'a str) -> Option<(&'a str, Vec<u32>, bool)> {
    let id = without_date(id);
    let (base, variant) = match effort_variant(id) {
        Some(base) => (base, true),
        None => (id, false),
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

/// Whether `id` names a release of this family, offered or not.
fn is_release(provider: &str, family: &str, id: &str) -> bool {
    snapshot::valid_id(id)
        && matches!(release(provider, id), Some((key, _, false)) if key == family)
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
            latest,
            effective: None,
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
    /// Rebuilds the catalog from the collected rows. Pins and released versions carry over, so a
    /// newer model moves no family. A catalog saved before versions were released (`None`)
    /// releases what it had in effect.
    pub(crate) fn refresh_catalog(
        &mut self,
        previous: &Catalog,
        released: Option<Released>,
    ) -> HostResult<()> {
        let mut released = released.unwrap_or_else(|| previous.versions(|f| &f.effective));
        for (provider, families) in &mut released {
            // A family that the Hub no longer serves has nothing to hold.
            families.retain(|family, _| curated(provider, family));
            if !families.iter().all(|(f, id)| is_release(provider, f, id)) {
                return Err(snapshot::unavailable());
            }
        }
        self.released = Some(released);
        self.catalog = Catalog::project(self, &previous.pins());
        self.catalog.revision = previous.revision;
        if &self.catalog != previous {
            self.catalog.advance()?;
        }
        Ok(())
    }

    pub(crate) fn change_pin(&mut self, pin: &Pin) -> HostResult<bool> {
        self.catalog
            .validate(&pin.provider, &pin.family, pin.model.as_deref())?;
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

    fn offers(&self, provider: &str, id: &str) -> bool {
        aliases::provider(provider)
            .and_then(|p| self.offered.get(&p))
            .is_some_and(|ids| ids.contains(id))
    }

    /// Never touches a pin. While one is set, the catalog and its revision stay the same.
    pub(crate) fn change_release(&mut self, release: &Release) -> HostResult<bool> {
        let mut released = self.released.clone().unwrap_or_default();
        let before = released
            .entry(release.provider.clone())
            .or_default()
            .insert(release.family.clone(), release.model.clone());
        // Under a pin the catalog need not list the released spelling as a member, so a repeat
        // asks whether the router still offers it as a model of this provider. A credential can
        // also offer a model that belongs to another provider.
        let listed = self
            .models
            .iter()
            .any(|m| m.provider == release.provider && m.id == release.model);
        if before.as_ref() == Some(&release.model)
            && listed
            && self.offers(&release.provider, &release.model)
        {
            return Ok(false);
        }
        self.catalog
            .validate(&release.provider, &release.family, Some(&release.model))?;
        let previous = std::mem::take(&mut self.catalog);
        self.refresh_catalog(&previous, Some(released))?;
        Ok(true)
    }

    /// The approved versions that differ from the released ones, for each provider the router offers models of.
    pub(crate) fn unreleased(&self, approved: &ApprovedModels) -> Vec<ApprovedModel> {
        let mut out = Vec::new();
        for (provider, families) in approved {
            let used = aliases::provider(provider)
                .and_then(|p| self.offered.get(&p))
                .is_some_and(|ids| !ids.is_empty());
            for (family, model) in families.iter().filter(|_| used) {
                let released = self
                    .released
                    .as_ref()
                    .and_then(|r| r.get(provider)?.get(family));
                if released != Some(model) {
                    out.push(ApprovedModel {
                        provider: provider.clone(),
                        family: family.clone(),
                        model: model.clone(),
                        offered: self.catalog.validate(provider, family, Some(model)).is_ok(),
                    });
                }
            }
        }
        out
    }

    /// The model a family runs, or why it runs none.
    pub(crate) fn effective(&self, provider: &str, family: &str) -> Result<String, String> {
        let name = format!("{provider}/{family}");
        let Some(row) = self
            .catalog
            .families
            .iter()
            .find(|f| f.provider == provider && f.family == family)
        else {
            return Err(format!("AI Router offers no release of {name}."));
        };
        if let Some(id) = &row.effective {
            return Ok(id.clone());
        }
        let released = self.released.as_ref();
        Err(if let Some(pin) = &row.pin {
            format!(
                "{name} is pinned to {pin}, which AI Router no longer offers. Change or clear the pin."
            )
        } else if let Some(id) = released.and_then(|r| r.get(provider)?.get(family)) {
            format!(
                "{name} is released at {id}, which AI Router no longer offers. Release another version."
            )
        } else {
            format!("{name} has no released version yet. Release one.")
        })
    }
}

impl Catalog {
    pub(crate) fn restore(&self, models: &mut [Model]) -> HostResult<()> {
        for row in &self.families {
            if let Some(pin) = &row.pin
                && !is_release(&row.provider, &row.family, pin)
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

    /// One version per family that has one: the newest offered or the one in effect.
    fn versions(&self, version: fn(&Selection) -> &Option<String>) -> Released {
        let mut versions = Released::new();
        for row in &self.families {
            if let Some(id) = version(row) {
                versions
                    .entry(row.provider.clone())
                    .or_default()
                    .insert(row.family.clone(), id.clone());
            }
        }
        versions
    }

    pub(crate) fn newest(&self) -> Released {
        self.versions(|f| &f.latest)
    }

    /// A family runs its pin, else its released version, and only while that ID is offered.
    pub(crate) fn project(snapshot: &Snapshot, pins: &Pins<'_>) -> Self {
        let unpinned: Pins<'_> = snapshot
            .released
            .iter()
            .flatten()
            .flat_map(|(provider, families)| {
                families
                    .iter()
                    .map(move |(family, id)| ((provider.as_str(), family.as_str()), id.as_str()))
            })
            .collect();
        let choice = |key: &(&str, &str)| pins.get(key).or(unpinned.get(key)).copied();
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
                if !variant && snapshot.offers(provider, id) {
                    // The ID in effect remains a member even when another spelling becomes
                    // the canonical ID for this release. A released ID behind a pin does
                    // not count: the published catalog must not depend on it.
                    if choice(&(provider, family)) == Some(id) {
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
        // A pinned or released family stays visible even if no release is offered.
        let mut latest: BTreeMap<_, _> = pins
            .keys()
            .chain(unpinned.keys())
            .map(|&key| (key, None))
            .collect();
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
                row.pin = pins.get(&(provider, family)).map(|&id| id.to_owned());
                row.effective = choice(&(provider, family)).and_then(|id| {
                    let member = models.iter_mut().find(|m| {
                        m.provider == provider && m.family.as_deref() == Some(family) && m.id == id
                    })?;
                    member.legacy = false;
                    Some(member.id.clone())
                });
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

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    /// Gives a catalog that differs from the stored one, whose revision is `stored`, a higher revision than every one
    /// before it. `floor` is the highest so far. Revision 0 is no revision Conn takes.
    pub(crate) fn number(&mut self, stored: Option<u64>, floor: u64) -> HostResult<()> {
        if self.revision == 0 || stored != Some(self.revision) {
            let next = floor.checked_add(1).ok_or_else(snapshot::unavailable)?;
            self.revision = self.revision.max(next);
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

    pub(crate) fn validate(
        &self,
        provider: &str,
        family: &str,
        model: Option<&str>,
    ) -> HostResult<()> {
        if !curated(provider, family) {
            return Err(invalid(
                "family",
                "Choose a curated family for this provider.",
            ));
        }
        if let Some(id) = model
            && !self.models.iter().any(|m| {
                m.provider == provider && m.family.as_deref() == Some(family) && m.id == id
            })
        {
            return Err(invalid(
                "model",
                "Choose an available model in this family.",
            ));
        }
        Ok(())
    }
}

/// Resolves a catalog provider and family to its concrete launch ID: the pin, else the released
/// version. The inner error says why the family is unavailable.
///
/// # Errors
/// Returns the snapshot refusal when AI Router is off, unconfigured or unreadable.
pub async fn resolve_model_family(
    host: &dyn Host,
    provider: &str,
    family: &str,
) -> HostResult<Result<String, String>> {
    if !host.extension_enabled(crate::SLUG).await? {
        return Err(Refusal::conflict(
            "extension.disabled",
            "AI Router is disabled.",
        ));
    }
    Ok(match api::read_snapshot(host).await? {
        Some(snapshot) => snapshot.effective(provider, family),
        None => Err("AI Router has collected no models yet.".to_owned()),
    })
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
