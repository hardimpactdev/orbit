//! `CodexBar`'s collector response, projected from the Hub's typed snapshot, and the current limits in it for the Hub's
//! Dashboard read.

use axum::Json;
use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use laravel::container::Inject;
use orbit_extension::{
    Host, HostResult,
    insights::{AiLimits, AiLimitsSource, AiProviderLimits, AiWindow, Gap, Reference},
};
use serde::Serialize;

use crate::{
    SLUG,
    api::{configured, read_snapshot},
    snapshot::{Account, AccountStatus, Pool, Provider, Snapshot, Window},
};

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Usage {
    updated_at: i64,
    providers: Vec<UsageProvider>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UsageProvider {
    id: &'static str,
    name: &'static str,
    accounts: Vec<UsageAccount>,
    active_accounts: usize,
    disabled_accounts: usize,
    success: u64,
    failed: u64,
    windows: Vec<UsageWindow>,
}

#[derive(Serialize)]
struct UsageAccount {
    id: String,
    label: String,
    plan: &'static str,
    disabled: bool,
    unavailable: bool,
    windows: Vec<UsageWindow>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UsageWindow {
    id: String,
    title: String,
    used_percent: f64,
    reset_at: Option<i64>,
    covered_accounts: usize,
    total_accounts: usize,
    basis: &'static str,
}

pub(super) async fn usage(host: Inject<dyn Host>) -> HostResult<Json<Usage>> {
    let usage = read_snapshot(&*host)
        .await?
        .map_or_else(Usage::default, |snapshot| {
            Usage::from_snapshot(snapshot, Utc::now())
        });
    Ok(Json(usage))
}

/// The AI Router's part of the Dashboard read.
pub(super) struct Limits;

impl AiLimitsSource for Limits {
    fn limits<'a>(
        &'a self,
        host: &'a dyn Host,
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<AiLimits, Gap>> {
        Box::pin(async move {
            let unavailable = |_| Gap::Unavailable;
            if !host.extension_enabled(SLUG).await.map_err(unavailable)? {
                return Err(Gap::Disabled);
            }
            if !configured(host).await.map_err(unavailable)? {
                return Err(Gap::NotConfigured);
            }
            // Before the first collection nothing is known, which is not the same as no limit.
            let snapshot = read_snapshot(host).await.map_err(unavailable)?;
            Ok(limits(snapshot.ok_or(Gap::Unavailable)?, now))
        })
    }
}

/// The limits in `snapshot` that still hold at `now`, by the same rules as [`usage`]. No account is named.
fn limits(snapshot: Snapshot, now: DateTime<Utc>) -> AiLimits {
    let collected_at = snapshot.collected_at;
    let providers = Usage::from_snapshot(snapshot, now).providers.into_iter();
    let providers = providers.map(|provider| AiProviderLimits {
        reference: Reference::AiProvider(provider.id.to_owned()),
        name: provider.name.to_owned(),
        active_accounts: provider.active_accounts,
        disabled_accounts: provider.disabled_accounts,
        path: format!("/api/v1/ai-router/providers/{}", provider.id),
        windows: provider
            .windows
            .into_iter()
            .map(|window| AiWindow {
                id: window.id,
                used_percent: window.used_percent,
                resets_at: window
                    .reset_at
                    .and_then(|at| DateTime::from_timestamp(at, 0)),
                covered_accounts: window.covered_accounts,
                total_accounts: window.total_accounts,
            })
            .collect(),
    });
    AiLimits {
        collected_at,
        providers: providers.collect(),
    }
}

impl Usage {
    fn from_snapshot(snapshot: Snapshot, now: DateTime<Utc>) -> Self {
        let providers = snapshot
            .providers
            .into_iter()
            .map(|pool| {
                let mut accounts = pool.accounts;
                for account in &mut accounts {
                    account
                        .windows
                        .retain(|window| window.resets_at.is_none_or(|reset| reset > now));
                }
                UsageProvider::from(Pool::new(pool.provider, accounts))
            })
            .collect();
        Self {
            updated_at: snapshot.collected_at.timestamp(),
            providers,
        }
    }
}

impl From<Pool> for UsageProvider {
    fn from(pool: Pool) -> Self {
        let (id, name) = match pool.provider {
            Provider::Antigravity => ("antigravity", "Antigravity"),
            Provider::Claude => ("claude", "Claude"),
            Provider::Codex => ("codex", "Codex"),
            Provider::Grok => ("xai", "Grok"),
            Provider::Kimi => ("kimi", "Kimi"),
        };
        let active_accounts = pool
            .accounts
            .iter()
            .filter(|account| !account.disabled)
            .count();
        let windows = pool
            .windows
            .into_iter()
            .map(|window| {
                let covered = pool
                    .accounts
                    .iter()
                    .filter(|account| {
                        !account.disabled
                            && account
                                .windows
                                .iter()
                                .any(|entry| entry.label == window.label)
                    })
                    .count();
                UsageWindow::new(window, covered, active_accounts)
            })
            .collect();
        Self {
            id,
            name,
            active_accounts,
            disabled_accounts: pool.accounts.len() - active_accounts,
            success: pool
                .accounts
                .iter()
                .fold(0_u64, |sum, account| sum.saturating_add(account.success)),
            failed: pool
                .accounts
                .iter()
                .fold(0_u64, |sum, account| sum.saturating_add(account.failed)),
            accounts: pool.accounts.into_iter().map(UsageAccount::from).collect(),
            windows,
        }
    }
}

impl From<Account> for UsageAccount {
    fn from(account: Account) -> Self {
        Self {
            id: account.id,
            label: account.label,
            plan: "",
            disabled: account.disabled,
            unavailable: matches!(
                account.status,
                AccountStatus::Unavailable | AccountStatus::Error | AccountStatus::Backoff
            ),
            windows: account
                .windows
                .into_iter()
                .map(|window| UsageWindow::new(window, 1, 1))
                .collect(),
        }
    }
}

impl UsageWindow {
    fn new(window: Window, covered_accounts: usize, total_accounts: usize) -> Self {
        Self {
            id: window.label.clone(),
            title: window.label,
            used_percent: window.used_percent,
            reset_at: window.resets_at.map(|reset| reset.timestamp()),
            covered_accounts,
            total_accounts,
            basis: if total_accounts > 1 {
                "Account average · estimated"
            } else {
                "Reported quota"
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn usage_uses_codexbar_ids_and_averages_only_unexpired_active_windows() {
        let now = DateTime::from_timestamp(2_000_000_000, 0).expect("fixture date");
        let active = Account {
            id: "grok-1".into(),
            auth_file: "internal.json".into(),
            provider: Provider::Grok,
            label: "Grok account".into(),
            disabled: false,
            status: AccountStatus::Enabled,
            windows: vec![
                Window::new("5h".into(), 90., Some(now)),
                Window::new("7d".into(), 30., None),
            ],
            success: 2,
            failed: 1,
        };
        let disabled = Account {
            id: "grok-2".into(),
            disabled: true,
            status: AccountStatus::Disabled,
            windows: vec![Window::new("7d".into(), 100., None)],
            ..active.clone()
        };
        let accounts = vec![active.clone(), disabled.clone()];
        let snapshot = Snapshot::new(now, accounts, vec![], BTreeMap::new());
        let usage =
            serde_json::to_value(Usage::from_snapshot(snapshot, now)).expect("encode usage");
        assert_eq!(usage["updatedAt"], now.timestamp());
        let pool = &usage["providers"][0];
        assert_eq!(pool["id"], "xai");
        assert_eq!(pool["activeAccounts"], 1);
        assert_eq!(pool["disabledAccounts"], 1);
        assert_eq!(
            pool["windows"],
            serde_json::json!([{
                "id": "7d", "title": "7d", "usedPercent": 30., "resetAt": null,
                "coveredAccounts": 1, "totalAccounts": 1, "basis": "Reported quota"
            }])
        );
        assert_eq!(pool["accounts"][1]["disabled"], true);
        assert!(!usage.to_string().contains("internal.json"));

        // The Dashboard gets the same limits, with the first reset and how many active accounts report each.
        let resets = |minutes| Some(now + chrono::TimeDelta::minutes(minutes));
        let soon = Account {
            id: "grok-3".into(),
            windows: vec![
                Window::new("5h".into(), 10., resets(30)),
                Window::new("7d".into(), 50., resets(90)),
            ],
            ..active.clone()
        };
        let silent = Account {
            id: "grok-4".into(),
            windows: vec![],
            ..active.clone()
        };
        let accounts = vec![active, disabled, soon, silent];
        let snapshot = Snapshot::new(now, accounts, vec![], BTreeMap::new());
        let found = limits(snapshot, now + chrono::TimeDelta::minutes(1));
        assert_eq!(found.collected_at, now);
        let shown = serde_json::to_value(&found.providers).expect("encode limits");
        let window = |id: &str, used: f64, minutes: i64, covered: usize| {
            serde_json::json!({
                "id": id, "used_percent": used, "resets_at": resets(minutes),
                "covered_accounts": covered, "total_accounts": 3
            })
        };
        assert_eq!(
            shown,
            serde_json::json!([{
                "ref": {"type": "ai_provider", "id": "xai"}, "name": "Grok",
                "active_accounts": 3, "disabled_accounts": 1,
                "windows": [window("7d", 40., 90, 2), window("5h", 10., 30, 1)],
                "path": "/api/v1/ai-router/providers/xai"
            }])
        );
        // It names no account.
        assert!(!shown.to_string().contains("Grok account"), "{shown}");
    }
}
