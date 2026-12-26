//! New models: what the AI Router offers and Core YAML neither approves nor prices.
//!
//! In a known family only a version above the newest one Core YAML names is new. The router also offers years of older
//! ones. Outside the known families nothing says what is old, so each model Core YAML does not name counts.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, TimeDelta, Utc};
use orbit_core_yaml::approved::{Approved, FAMILIES};
use orbit_extension::{Host, HostResult, NewModel, Refusal};

use crate::{
    aliases, api,
    catalog::{effort_variant, release, without_date},
    lifecycle,
    snapshot::Snapshot,
};

/// The collector reads the router every two minutes. An older snapshot means it no longer answers.
const MAX_AGE: TimeDelta = TimeDelta::minutes(30);
/// Longer than any vendor's ID. A task brief names these.
const MAX_ID: usize = 100;

/// Words, without a trailing number, that name an image, voice or video model.
const MEDIA: [&str; 22] = [
    "audio",
    "banana",
    "dictation",
    "image",
    "imagen",
    "images",
    "imagine",
    "live",
    "lyria",
    "music",
    "realtime",
    "sora",
    "speech",
    "stt",
    "transcribe",
    "transcription",
    "tts",
    "veo",
    "video",
    "videos",
    "voice",
    "whisper",
];

pub(super) async fn new_models() -> HostResult<Option<Vec<NewModel>>> {
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(lifecycle::database_error)?;
    let snapshot = api::read_snapshot(&*host).await?.ok_or_else(|| {
        Refusal::new(
            503,
            "ai_router.snapshot_unavailable",
            "AI Router has collected no models yet.",
        )
    })?;
    fresh(&snapshot, Utc::now())?;
    Ok(Some(find(&snapshot, &orbit_core_yaml::recipe().approved)))
}

fn fresh(snapshot: &Snapshot, now: DateTime<Utc>) -> HostResult<()> {
    if now - snapshot.collected_at > MAX_AGE {
        return Err(Refusal::new(
            503,
            "ai_router.snapshot_unavailable",
            "AI Router has not answered for more than 30 minutes.",
        ));
    }
    Ok(())
}

/// A model ID read as a release of a known family, whoever offers it.
struct Known<'a> {
    provider: &'static str,
    family: &'a str,
    version: Vec<u32>,
    variant: bool,
}

impl<'a> Known<'a> {
    fn parse(id: &'a str) -> Option<Self> {
        FAMILIES.iter().find_map(|&(provider, _)| {
            let (family, version, variant) = release(provider, id)?;
            Some(Self {
                provider,
                family,
                version,
                variant,
            })
        })
    }

    /// The vendor's own spelling of this release: undated, and dashed for Claude.
    fn id(&self) -> String {
        let version = |separator| {
            self.version
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(separator)
        };
        match self.provider {
            "claude" => format!("claude-{}-{}", self.family, version("-")),
            "codex" => format!("gpt-{}-{}", version("."), self.family),
            "grok" => format!("grok-{}", version(".")),
            _ if self.version.is_empty() => format!("gemini-{}", self.family),
            _ => format!("gemini-{}-{}", version("."), self.family),
        }
    }
}

/// The ID without a context suffix such as `[1m]`.
fn plain(id: &str) -> &str {
    id.split_once('[').map_or(id, |(id, _)| id)
}

/// The one ID of a model outside the known families: without its date and effort level.
fn base(id: &str) -> &str {
    let id = without_date(id);
    without_date(effort_variant(id).unwrap_or(id))
}

fn media(id: &str) -> bool {
    id.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| MEDIA.contains(&word.trim_end_matches(|c: char| c.is_ascii_digit())))
}

fn nameable(id: &str) -> bool {
    id.len() <= MAX_ID
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:/".contains(&b))
}

fn find(snapshot: &Snapshot, approved: &Approved) -> Vec<NewModel> {
    let named: BTreeSet<&str> = approved
        .models
        .values()
        .flat_map(BTreeMap::values)
        .chain(approved.model_prices.keys())
        .map(String::as_str)
        .collect();
    let mut newest: BTreeMap<(&str, &str), Vec<u32>> = BTreeMap::new();
    for known in named.iter().filter_map(|id| Known::parse(id)) {
        let version = newest.entry((known.provider, known.family)).or_default();
        if known.version > *version {
            *version = known.version;
        }
    }
    let offered: BTreeSet<&str> = snapshot
        .offered
        .values()
        .flatten()
        .map(String::as_str)
        .collect();
    let mut found: BTreeMap<String, NewModel> = BTreeMap::new();
    for row in &snapshot.models {
        let model = plain(&row.id);
        // A provider the router does not know is an operator's own endpoint, not a vendor.
        let Some(owner) = aliases::provider(&row.provider) else {
            continue;
        };
        if !offered.contains(row.id.as_str()) || !nameable(model) || media(model) {
            continue;
        }
        let new = if let Some(known) = Known::parse(model) {
            if known.variant
                || newest
                    .get(&(known.provider, known.family))
                    .is_some_and(|newest| known.version <= *newest)
            {
                continue;
            }
            NewModel {
                id: known.id(),
                model: model.to_owned(),
                provider: known.provider.to_owned(),
                family: Some(known.family.to_owned()),
            }
        } else {
            let id = base(model);
            // The router advertises some names for another model it runs instead.
            let alias = row
                .canonical_id
                .as_deref()
                .is_some_and(|canonical| base(canonical) != id);
            if alias || named.iter().any(|named| base(named) == id) {
                continue;
            }
            NewModel {
                id: id.to_owned(),
                model: model.to_owned(),
                provider: owner.as_str().to_owned(),
                family: None,
            }
        };
        // Of several spellings, name the one that is the ID itself, else the shortest.
        let rank = |m: &NewModel| (m.model != m.id, m.model.len(), m.model.clone());
        found
            .entry(new.id.clone())
            .and_modify(|best| {
                if rank(&new) < rank(best) {
                    best.clone_from(&new);
                }
            })
            .or_insert(new);
    }
    found.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A Core YAML of its own, so approving a model never edits this test.
    fn approved() -> Approved {
        let mut approved = orbit_core_yaml::recipe().approved.clone();
        let price = approved.model_prices.values().next().unwrap().clone();
        approved.models = [
            ("claude", "opus", "claude-opus-5-6"),
            ("codex", "astra", "gpt-6.3-astra"),
        ]
        .map(|(provider, family, id)| {
            (
                provider.to_owned(),
                [(family.to_owned(), id.to_owned())].into(),
            )
        })
        .into();
        approved.model_prices = [
            "claude-opus-5-6",
            "gpt-6.3-astra",
            "gemini-helium",
            "gpt-oss",
        ]
        .map(|id| (id.to_owned(), price.clone()))
        .into();
        approved
    }

    fn snapshot(rows: &[(&str, &str)]) -> Snapshot {
        let models: Vec<_> = rows
            .iter()
            .map(|(provider, id)| json!({"provider": provider, "id": id}))
            .collect();
        let offered: Vec<_> = rows.iter().map(|(_, id)| id).collect();
        serde_json::from_value(json!({
            "collected_at": Utc::now(), "accounts": [], "providers": [],
            "models": models, "offered": {"codex": offered},
        }))
        .unwrap()
    }

    fn ids(rows: &[(&str, &str)]) -> Vec<(String, String)> {
        find(&snapshot(rows), &approved())
            .into_iter()
            .map(|m| (m.id, m.model))
            .collect()
    }

    #[test]
    fn variants_media_older_and_named_models_are_not_new() {
        let quiet = [
            ("claude", "claude-opus-5-6"),
            ("claude", "claude-opus-5-6-20261101"),
            ("claude", "claude-opus-5.6"),
            ("claude", "claude-opus-5-6[1m]"),
            ("claude", "claude-opus-4-1"),
            ("antigravity", "claude-opus-5-6-high"),
            ("codex", "gpt-6.3-astra-xhigh"),
            ("codex", "gpt-7-astra-high"),
            ("codex", "gpt-oss"),
            ("codex", "gpt-oss-medium"),
            ("antigravity", "gemini-helium"),
            ("codex", "gpt-image-3"),
            ("codex", "gpt-7-realtime"),
            ("codex", "gpt-7-astra-voice"),
            ("grok", "grok-imagine-video"),
            ("antigravity", "veo3-preview"),
            ("antigravity", "gemini-5-native-audio"),
            ("my-endpoint", "my-model"),
        ];
        assert_eq!(ids(&quiet), []);
    }

    #[test]
    fn every_spelling_of_a_new_model_is_one_item() {
        let pair = |id: &str, model: &str| (id.to_owned(), model.to_owned());
        assert_eq!(
            ids(&[
                ("claude", "claude-opus-7-20270301"),
                ("claude", "claude-opus-7"),
                ("antigravity", "claude-opus-7-high"),
                ("codex", "gpt-6.10-astra"),
                // No approved version yet, so any version of a known family is new.
                ("grok", "grok-5"),
                // Outside the known families, with and without the model behind the variants.
                ("codex", "gpt-7-nova"),
                ("codex", "gpt-7-nova-high"),
                ("antigravity", "gemini-5-argon-high"),
                ("antigravity", "gemini-5-argon-low"),
            ]),
            [
                pair("claude-opus-7", "claude-opus-7"),
                pair("gemini-5-argon", "gemini-5-argon-low"),
                pair("gpt-6.10-astra", "gpt-6.10-astra"),
                pair("gpt-7-nova", "gpt-7-nova"),
                pair("grok-5", "grok-5"),
            ]
        );
        // The ID stays the same when the router offers only a dated spelling.
        assert_eq!(
            ids(&[("claude", "claude-opus-7-20270301")]),
            [pair("claude-opus-7", "claude-opus-7-20270301")]
        );
    }

    #[test]
    fn a_name_that_is_no_plain_id_never_reaches_a_brief() {
        let long = format!("gpt-{}", "x".repeat(120));
        assert_eq!(ids(&[("codex", "-gpt-9-nova"), ("codex", &long)]), []);
    }

    #[test]
    fn a_router_that_stopped_answering_leaves_the_models_unknown() {
        let snapshot = snapshot(&[("codex", "gpt-7-nova")]);
        fresh(&snapshot, snapshot.collected_at + MAX_AGE).unwrap();
        let later = snapshot.collected_at + MAX_AGE + TimeDelta::seconds(1);
        let error = fresh(&snapshot, later).unwrap_err();
        assert_eq!(error.code, "ai_router.snapshot_unavailable");
    }
}
