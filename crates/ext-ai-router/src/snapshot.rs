//! Typed payload shared by the collector and the extension's snapshot readers.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    aliases,
    catalog::{self, Catalog, Released},
};
use async_nats::jetstream;
use chrono::{DateTime, Utc};
use orbit_extension::{Host, HostResult, Refusal};
use serde::{Deserialize, Serialize};

pub(crate) const BUCKET: &str = "orbit_ai_router_snapshot";
pub(crate) const KEY: &str = "snapshot";
pub(crate) const CATALOG_KEY: &str = "catalog";

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Provider {
    Antigravity,
    Claude,
    Codex,
    Grok,
    Kimi,
}

impl Provider {
    /// The router provider backing a built-in Conn instance.
    pub(crate) fn from_instance(provider: &str) -> Option<Self> {
        match provider {
            "claudeAgent" => Some(Provider::Claude),
            "codex" => Some(Provider::Codex),
            "grok" => Some(Provider::Grok),
            "antigravity" => Some(Provider::Antigravity),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Grok => "grok",
            Self::Kimi => "kimi",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Window {
    pub(crate) label: String,
    pub(crate) used_percent: f64,
    pub(crate) remaining_percent: f64,
    pub(crate) resets_at: Option<DateTime<Utc>>,
}

impl Window {
    pub(crate) fn new(label: String, used_percent: f64, resets_at: Option<DateTime<Utc>>) -> Self {
        let used_percent = used_percent.clamp(0., 100.);
        Self {
            label,
            used_percent,
            remaining_percent: 100. - used_percent,
            resets_at,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AccountStatus {
    Enabled,
    Disabled,
    Unavailable,
    Error,
    Backoff,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Account {
    pub(crate) id: String,
    pub(crate) auth_file: String,
    pub(crate) provider: Provider,
    pub(crate) label: String,
    pub(crate) disabled: bool,
    pub(crate) status: AccountStatus,
    pub(crate) windows: Vec<Window>,
    pub(crate) success: u64,
    pub(crate) failed: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Pool {
    pub(crate) provider: Provider,
    pub(crate) accounts: Vec<Account>,
    pub(crate) windows: Vec<Window>,
}

impl Pool {
    pub(crate) fn new(provider: Provider, accounts: Vec<Account>) -> Self {
        let mut totals: BTreeMap<&str, (f64, f64, Option<DateTime<Utc>>)> = BTreeMap::new();
        for window in accounts
            .iter()
            .filter(|a| !a.disabled)
            .flat_map(|a| &a.windows)
        {
            let (sum, count, reset) = totals.entry(&window.label).or_default();
            *sum += window.used_percent;
            *count += 1.;
            if let Some(at) = window.resets_at {
                *reset = Some(reset.map_or(at, |old| old.min(at)));
            }
        }
        let mut windows: Vec<_> = totals
            .into_iter()
            .map(|(label, (sum, count, reset))| Window::new(label.into(), sum / count, reset))
            .collect();
        crate::quota::sort(&mut windows);
        Self {
            provider,
            accounts,
            windows,
        }
    }
}

/// Public model fields must pass the same checks at collection and on upgrade.
/// Borrow account and credential fields only for the duration of validation.
pub(crate) struct Metadata<'a> {
    private: Vec<&'a str>,
}

impl<'a> Metadata<'a> {
    pub(crate) fn new(values: impl IntoIterator<Item = &'a str>) -> Self {
        Self {
            private: values.into_iter().filter(|s| !s.is_empty()).collect(),
        }
    }

    fn contains_private(&self, value: &str) -> bool {
        self.private
            .iter()
            .any(|&private| value == private || (private.len() >= 6 && value.contains(private)))
    }

    pub(crate) fn provider_key(&self, value: &str) -> bool {
        aliases::provider(value).is_some_and(|p| p.as_str() == value)
            || (valid_id(value) && !self.contains_private(value))
    }

    pub(crate) fn model_id(&self, value: &str) -> bool {
        valid_id(value) && (!self.contains_private(value) || catalog::native_model_id(value))
    }

    pub(crate) fn display_name(&self, name: &str) -> Option<String> {
        let name = name.trim();
        (!name.is_empty()
            && name.len() <= 128
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || " .-_()+/".contains(c))
            && !self.contains_private(name)
            && !sensitive(name))
        .then(|| name.to_owned())
    }

    /// The router's discrete effort levels, in its order. One unreadable level
    /// makes the whole list unknown, so a partial list is never published.
    pub(crate) fn effort_levels(&self, levels: &[String]) -> Option<Vec<String>> {
        let mut known: Vec<String> = Vec::with_capacity(levels.len());
        for level in levels {
            if !(1..=32).contains(&level.len())
                || !level
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b))
                || self.contains_private(level)
                || sensitive(level)
            {
                return None;
            }
            if !known.contains(level) {
                known.push(level.clone());
            }
        }
        (!known.is_empty() && known.len() <= 16).then_some(known)
    }
}

fn sensitive(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    [
        "bearer",
        "token",
        "secret",
        "password",
        "credential",
        "api_key",
        "api-key",
        "sk-",
        ".json",
        "://",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
        || orbit_gateway_core::redact::redact_credentials(value) != value
}

pub(crate) fn valid_id(value: &str) -> bool {
    (1..=256).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:/[]".contains(&b))
        && !sensitive(value)
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Model {
    pub(crate) id: String,
    pub(crate) provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) canonical_id: Option<String>,
    // Retained in catalog.models only. Keep the original data rows unchanged.
    #[serde(skip_serializing, default)]
    pub(crate) display_name: Option<String>,
    // From the router's model definitions. Also retained in catalog.models only.
    #[serde(skip_serializing, default)]
    pub(crate) effort_levels: Option<Vec<String>>,
    #[serde(skip_serializing, default)]
    pub(crate) context_window: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Snapshot {
    pub(crate) collected_at: DateTime<Utc>,
    pub(crate) accounts: Vec<Account>,
    pub(crate) providers: Vec<Pool>,
    pub(crate) models: Vec<Model>,
    #[serde(default)]
    pub(crate) catalog: Catalog,
    /// `None` when just collected, or when saved before families had released versions.
    #[serde(default)]
    pub(crate) released: Option<Released>,
    pub(crate) offered: BTreeMap<Provider, BTreeSet<String>>,
}

impl Snapshot {
    pub(crate) fn new(
        collected_at: DateTime<Utc>,
        accounts: Vec<Account>,
        models: Vec<Model>,
        offered: BTreeMap<Provider, BTreeSet<String>>,
    ) -> Self {
        let mut groups: BTreeMap<Provider, Vec<Account>> = BTreeMap::new();
        for account in &accounts {
            groups
                .entry(account.provider)
                .or_default()
                .push(account.clone());
        }
        let providers = groups
            .into_iter()
            .map(|(provider, members)| Pool::new(provider, members))
            .collect();
        let mut snapshot = Self {
            catalog: Catalog::default(),
            released: None,
            collected_at,
            accounts,
            providers,
            models,
            offered,
        };
        snapshot.catalog = Catalog::project(&snapshot, &BTreeMap::new());
        snapshot
    }
}

/// Test applications can supply the same snapshot bytes normally read from `JetStream`.
#[cfg(feature = "test-fixtures")]
#[derive(Debug, Default)]
pub struct SnapshotFixture(pub std::sync::Mutex<Option<Vec<u8>>>);

pub(crate) async fn read(host: &dyn Host) -> HostResult<Option<Snapshot>> {
    #[cfg(feature = "test-fixtures")]
    if let Ok(fixture) = laravel::resolve::<SnapshotFixture>().await {
        return fixture
            .0
            .lock()
            .expect("snapshot fixture")
            .as_deref()
            .map(decode)
            .transpose();
    }
    let js = jetstream::new(host.nats().map_err(|_| unavailable())?);
    let bucket = js.get_key_value(BUCKET).await.map_err(|_| unavailable())?;
    load(&bucket).await
}

pub(crate) async fn load(bucket: &jetstream::kv::Store) -> HostResult<Option<Snapshot>> {
    let entry = bucket.get(KEY).await.map_err(|_| unavailable())?;
    entry.map(|payload| decode(&payload)).transpose()
}

// A committed snapshot is the starting point for both refresh and PATCH.
// Check the actual bytes before replacing the last readable revision.
pub(crate) fn encode(snapshot: &Snapshot) -> HostResult<Vec<u8>> {
    let payload = serde_json::to_vec(snapshot).map_err(|_| unavailable())?;
    let stored = decode(&payload)?;
    if stored.catalog != snapshot.catalog || stored.released != snapshot.released {
        return Err(unavailable());
    }
    Ok(payload)
}

pub(crate) fn decode(payload: &[u8]) -> HostResult<Snapshot> {
    let mut snapshot: Snapshot = serde_json::from_slice(payload).map_err(|_| unavailable())?;
    let metadata = Metadata::new(snapshot.accounts.iter().flat_map(|account| {
        [
            account.id.as_str(),
            account.auth_file.as_str(),
            account.label.as_str(),
        ]
    }));
    // Only names, validated pins and released versions survive from a stored catalog.
    // Rebuild all public rows from sanitized data, including on pre-catalog upgrades.
    let mut previous = std::mem::take(&mut snapshot.catalog);
    previous.restore(&mut snapshot.models)?;
    snapshot.models.retain_mut(|row| {
        if !metadata.model_id(&row.id) || !metadata.provider_key(&row.provider) {
            return false;
        }
        row.canonical_id = row.canonical_id.take().filter(|id| metadata.model_id(id));
        row.display_name = row
            .display_name
            .as_deref()
            .and_then(|name| metadata.display_name(name));
        row.effort_levels = row
            .effort_levels
            .take()
            .and_then(|levels| metadata.effort_levels(&levels));
        row.context_window = row.context_window.filter(|&tokens| tokens > 0);
        true
    });
    if previous == Catalog::default() && snapshot.released.is_none() {
        // Before the catalog existed, the newest offered model was the one in effect.
        snapshot.released = Some(Catalog::project(&snapshot, &BTreeMap::new()).newest());
        previous = Catalog::project(&snapshot, &BTreeMap::new());
    }
    let released = snapshot.released.take();
    snapshot.refresh_catalog(&previous, released)?;
    Ok(snapshot)
}

pub(crate) fn unavailable() -> Refusal {
    Refusal::new(
        503,
        "ai_router.snapshot_unavailable",
        "The AI Router snapshot could not be read.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// One collection of Codex models, after the snapshot a Hub had stored.
    fn collected(ids: &[&str], stored: Option<&Snapshot>) -> Snapshot {
        let models = ids
            .iter()
            .map(|id| serde_json::from_value(json!({"provider":"codex", "id":id})).unwrap())
            .collect();
        let offered = BTreeMap::from([(
            Provider::Codex,
            ids.iter().map(|&id| id.to_owned()).collect(),
        )]);
        let mut next = Snapshot::new(Utc::now(), vec![], models, offered);
        let (catalog, released) = stored.map_or_default(|s| {
            let s = decode(&encode(s).unwrap()).unwrap();
            (s.catalog, s.released)
        });
        next.refresh_catalog(&catalog, released).unwrap();
        next
    }

    fn release(
        snapshot: &mut Snapshot,
        provider: &str,
        family: &str,
        id: &str,
    ) -> HostResult<bool> {
        let body = json!({"provider":provider, "family":family, "model":id}).to_string();
        snapshot.change_release(&catalog::Release::parse(body.as_bytes()).unwrap())
    }

    fn pin(snapshot: &mut Snapshot, id: Option<&str>) {
        let body = json!({"provider":"codex", "family":"astra", "model":id}).to_string();
        let pin = catalog::Pin::parse(body.as_bytes()).unwrap();
        assert!(snapshot.change_pin(&pin).unwrap());
    }

    /// `latest`, `effective` and `pin` of the only family, then the catalog's revision.
    fn astra(snapshot: &Snapshot) -> Value {
        let catalog = serde_json::to_value(&snapshot.catalog).unwrap();
        let row = &catalog["families"][0];
        json!([
            row["latest"],
            row["effective"],
            row["pin"],
            catalog["revision"]
        ])
    }

    const OLD: &str = "gpt-5.5-astra";
    const NEW: &str = "gpt-5.6-astra";

    #[test]
    fn model_family_upgrade_and_restart_keep_the_effective_version() {
        let mut stored = collected(&[OLD], None);
        assert!(release(&mut stored, "codex", "astra", OLD).unwrap());
        // What a Hub saved before versions were released, and before it had a catalog.
        let without = |keys: &[&str]| {
            let mut raw = serde_json::to_value(&stored).unwrap();
            for key in keys {
                raw.as_object_mut().unwrap().remove(*key).unwrap();
            }
            decode(raw.to_string().as_bytes()).unwrap()
        };
        let upgraded = without(&["released"]);
        assert_eq!(astra(&upgraded), json!([OLD, OLD, null, 2]));
        assert_eq!(astra(&without(&["released", "catalog"]))[1], OLD);

        // The first collection already offers a newer model, then the Hub restarts.
        let next = collected(&[OLD, NEW], Some(&upgraded));
        assert_eq!(astra(&next), json!([NEW, OLD, null, 3]));
        let mut again = collected(&[OLD, NEW], Some(&next));
        assert_eq!(astra(&again), json!([NEW, OLD, null, 3]));
        assert!(again.models.iter().any(|m| m.id == NEW), "usable by its ID");

        // An upgrade under a pin releases the pinned version, which was the one in effect.
        pin(&mut again, Some(NEW));
        let mut raw = serde_json::to_value(&again).unwrap();
        raw.as_object_mut().unwrap().remove("released");
        let mut pinned = decode(raw.to_string().as_bytes()).unwrap();
        assert_eq!(astra(&pinned), json!([NEW, NEW, NEW, 4]));
        pin(&mut pinned, None);
        assert_eq!(astra(&pinned), json!([NEW, NEW, null, 5]));
    }

    #[test]
    fn model_family_release_moves_the_version_and_a_pin_wins() {
        let mut hub = collected(&[OLD, NEW, "gpt-5.6-terra", "gpt-5.6-astra-high"], None);
        assert_eq!(astra(&hub), json!([NEW, null, null, 1]));
        let reason = hub.effective("codex", "astra").unwrap_err();
        assert!(reason.contains("no released version"), "{reason}");
        assert!(release(&mut hub, "codex", "astra", OLD).unwrap());
        assert_eq!(astra(&hub), json!([NEW, OLD, null, 2]));
        assert!(!release(&mut hub, "codex", "astra", OLD).unwrap());

        let before = encode(&hub).unwrap();
        for (provider, family, id) in [
            ("codex", "astra", "gpt-5.7-astra"),
            ("codex", "astra", "gpt-5.6-terra"),
            ("codex", "astra", "gpt-5.6-astra-high"),
            ("codex", "terra", NEW),
            ("claude", "astra", NEW),
            ("claude", "opus", NEW),
        ] {
            let error = release(&mut hub, provider, family, id).unwrap_err();
            assert_eq!(error.code, "validation.failed", "{provider}/{family} {id}");
        }
        assert!(
            catalog::Release::parse(br#"{"provider":"codex","family":"astra","model":null}"#)
                .is_err()
        );
        assert_eq!(encode(&hub).unwrap(), before);

        // Under a pin a release changes no published value, and clearing the pin shows it.
        pin(&mut hub, Some(OLD));
        assert!(release(&mut hub, "codex", "astra", NEW).unwrap());
        assert_eq!(astra(&hub), json!([NEW, OLD, OLD, 3]));
        let mut hub = decode(&encode(&hub).unwrap()).unwrap();
        pin(&mut hub, None);
        assert_eq!(astra(&hub), json!([NEW, NEW, null, 4]));

        assert!(release(&mut hub, "codex", "astra", OLD).unwrap());
        let gone = collected(&[NEW], Some(&hub));
        assert_eq!(astra(&gone), json!([NEW, null, null, 6]));
        let reason = gone.effective("codex", "astra").unwrap_err();
        assert!(reason.contains(OLD), "{reason}");
        let back = collected(&[OLD, NEW], Some(&gone));
        assert_eq!(astra(&back), json!([NEW, OLD, null, 7]));
        assert_eq!(back.effective("codex", "astra").unwrap(), OLD);
    }

    /// What a rollout still has to release. Its release under a pin changes the version, never the pin.
    #[test]
    fn model_family_rollout_releases_what_is_approved_and_keeps_a_pin() {
        let approved = |provider: &str, family: &str, id: &str| {
            orbit_extension::ApprovedModels::from([(
                provider.to_owned(),
                [(family.to_owned(), id.to_owned())].into(),
            )])
        };
        let mut hub = collected(&[OLD, NEW], None);
        release(&mut hub, "codex", "astra", OLD).unwrap();
        pin(&mut hub, Some(OLD));
        assert_eq!(hub.unreleased(&approved("codex", "astra", OLD)), []);
        let new = hub.unreleased(&approved("codex", "astra", NEW));
        assert_eq!(new.len(), 1);
        assert!(new[0].offered && new[0].model == NEW);
        release(&mut hub, "codex", "astra", &new[0].model).unwrap();
        assert_eq!(hub.unreleased(&approved("codex", "astra", NEW)), []);
        assert_eq!(astra(&hub), json!([NEW, OLD, OLD, 3]));

        // Not offered yet, and a provider this router has no account for.
        let later = hub.unreleased(&approved("codex", "astra", "gpt-5.7-astra"));
        assert!(!later[0].offered);
        assert_eq!(hub.unreleased(&approved("grok", "grok", "grok-4.7")), []);
    }

    #[test]
    fn model_family_reads_pre_catalog_snapshot_and_refuses_malformed_patches() {
        let bytes = br#"{
            "collected_at":"2026-12-22T00:00:00Z", "accounts":[], "providers":[],
            "models":[{"provider":"codex","id":"gpt-6-astra"}],
            "offered":{"codex":["gpt-6-astra"]}
        }"#;
        let old = decode(bytes).unwrap();
        let reply = serde_json::to_value(crate::api::Models::from(Some(old))).unwrap();
        assert_eq!(reply["catalog"]["families"][0]["effective"], "gpt-6-astra");
        assert_eq!(reply["catalog"]["revision"], 0);
        for body in [
            r#"{"provider":"codex","family":"astra"}"#,
            r#"["codex","astra",null]"#,
            r#"{"provider":"codex","family":"astra","model":null,"model":"private"}"#,
            r#"{"provider":"codex","family":"astra","model":null,"extra":"private"}"#,
        ] {
            let error = crate::catalog::Pin::parse(body.as_bytes()).err().unwrap();
            assert_eq!(error.code, "validation.failed");
            assert!(!error.body().to_string().contains("private"));
        }
        assert_eq!(
            decode(b"private").unwrap_err().code,
            "ai_router.snapshot_unavailable"
        );
    }

    #[test]
    fn model_family_write_refuses_unreadable_or_inconsistent_catalog() {
        let mut snapshot = decode(
            br#"{
            "collected_at":"2026-12-22T00:00:00Z", "accounts":[], "providers":[],
            "models":[{"provider":"codex","id":"gpt-6-astra"}],
            "offered":{"codex":["gpt-6-astra"]}
        }"#,
        )
        .unwrap();
        let mut catalog = serde_json::to_value(&snapshot.catalog).unwrap();
        catalog["families"][0]["pin"] = serde_json::json!("private@example.test");
        snapshot.catalog = serde_json::from_value(catalog).unwrap();
        let refusal = encode(&snapshot).unwrap_err();
        assert_eq!(refusal.code, "ai_router.snapshot_unavailable");
        assert!(!refusal.body().to_string().contains("private"));
        snapshot.catalog = Catalog::default();
        assert_eq!(
            encode(&snapshot).unwrap_err().code,
            "ai_router.snapshot_unavailable"
        );
    }

    #[test]
    fn model_family_upgrade_filters_private_rows_before_read_and_pin() {
        let bytes = br#"{
            "collected_at":"2026-12-22T00:00:00Z",
            "accounts":[{"id":"private-index","auth_file":"private-file","label":"private-label",
                "provider":"codex","disabled":false,"status":"enabled","windows":[],"success":0,"failed":0}],
            "providers":[],
            "models":[
                {"provider":"codex","id":"gpt-6-astra","canonical_id":"private@example.test"},
                {"provider":"codex","id":"private@example.test"},
                {"provider":"private-label","id":"other"},
                {"provider":"codex","id":"private-index"},
                {"provider":"codex","id":"extra-sk-ant-synthetic"},
                {"provider":"codex","id":"gpt-6.1-astra","display_name":"Astra sk-ant-synthetic"}
            ],
            "offered":{"codex":["gpt-6-astra","gpt-6.1-astra","private@example.test"]}
        }"#;
        let check = |snapshot| {
            let answer = serde_json::to_value(crate::api::Models::from(Some(snapshot))).unwrap();
            let public = answer.to_string();
            assert!(!public.contains("private"));
            assert!(!public.contains("synthetic"));
            assert_eq!(answer["data"].as_array().unwrap().len(), 2);
            answer["catalog"]["families"][0]["effective"].clone()
        };
        assert_eq!(check(decode(bytes).unwrap()), "gpt-6.1-astra");
        let mut snapshot = decode(bytes).unwrap();
        let pin = crate::catalog::Pin::parse(
            br#"{"provider":"codex","family":"astra","model":"gpt-6-astra"}"#,
        )
        .unwrap();
        assert!(snapshot.change_pin(&pin).unwrap());
        let stored = serde_json::to_vec(&snapshot).unwrap();
        assert_eq!(check(decode(&stored).unwrap()), "gpt-6-astra");
    }

    #[test]
    fn snapshot_round_trips_with_pool_averages_and_earliest_reset() {
        let at = DateTime::from_timestamp(2_000_000_000, 0).expect("fixture date");
        let account = |id: &str, used, resets_at, disabled| Account {
            id: id.into(),
            auth_file: format!("{id}.json"),
            provider: Provider::Codex,
            label: id.into(),
            disabled,
            status: if disabled {
                AccountStatus::Disabled
            } else {
                AccountStatus::Enabled
            },
            windows: vec![Window::new("5h".into(), used, resets_at)],
            success: 0,
            failed: 0,
        };
        let accounts = vec![
            account("a", 30., Some(at), false),
            account("b", 50., Some(at + chrono::TimeDelta::hours(1)), false),
            account("c", 100., None, true),
        ];
        let raw = serde_json::to_vec(&Snapshot::new(at, accounts, vec![], BTreeMap::new()))
            .expect("encode snapshot");
        let parsed: Snapshot = serde_json::from_slice(&raw).expect("decode snapshot");
        assert_eq!(parsed.collected_at, at);
        assert_eq!(parsed.providers[0].accounts.len(), 3);
        let window = &parsed.providers[0].windows[0];
        assert!((window.used_percent - 40.).abs() < f64::EPSILON);
        assert!((window.remaining_percent - 60.).abs() < f64::EPSILON);
        assert_eq!(window.resets_at, Some(at));
    }
}
