//! Typed payload shared by the collector and the extension's snapshot readers.

use std::collections::{BTreeMap, BTreeSet};

use crate::catalog::Catalog;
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

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Model {
    pub(crate) id: String,
    pub(crate) provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) canonical_id: Option<String>,
    // Retained in catalog.models only. Keep the original data rows unchanged.
    #[serde(skip_serializing, default)]
    pub(crate) display_name: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Snapshot {
    pub(crate) collected_at: DateTime<Utc>,
    pub(crate) accounts: Vec<Account>,
    pub(crate) providers: Vec<Pool>,
    pub(crate) models: Vec<Model>,
    #[serde(default)]
    pub(crate) catalog: Catalog,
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
            collected_at,
            accounts,
            providers,
            models,
            offered,
        };
        snapshot.catalog = Catalog::project(&snapshot);
        snapshot
    }
}

pub(crate) async fn read(host: &dyn Host) -> HostResult<Option<Snapshot>> {
    let js = jetstream::new(host.nats().map_err(|_| unavailable())?);
    let bucket = js.get_key_value(BUCKET).await.map_err(|_| unavailable())?;
    load(&bucket).await
}

pub(crate) async fn load(bucket: &jetstream::kv::Store) -> HostResult<Option<Snapshot>> {
    let entry = bucket.get(KEY).await.map_err(|_| unavailable())?;
    entry.map(|payload| decode(&payload)).transpose()
}

fn decode(payload: &[u8]) -> HostResult<Snapshot> {
    let mut snapshot: Snapshot = serde_json::from_slice(payload).map_err(|_| unavailable())?;
    // A snapshot from before catalog publication has only models and offered.
    if snapshot.catalog == Catalog::default() && !snapshot.models.is_empty() {
        snapshot.catalog = Catalog::project(&snapshot);
    }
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
