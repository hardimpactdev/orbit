use axum::{Json, body::Bytes, extract::Path};
use chrono::{DateTime, Utc};
use laravel::container::Inject;
use orbit_extension::{ApprovedModel, ApprovedModels, Host, HostResult, Refusal};
use serde::Serialize;

use crate::{
    SLUG, aliases,
    catalog::{Catalog, Pin, Release, Released},
    collector::{AccountSwitch, FetchError, Management},
    lifecycle::{LOCK_KEY, database_error},
    runtime::{Collector, load_config},
    snapshot::{self, Account, AccountStatus, Model, Pool, Provider, Snapshot, Window},
};

#[derive(Serialize)]
pub(super) struct Data<T> {
    data: T,
}

impl<T> Data<T> {
    pub(super) fn json(data: T) -> Json<Self> {
        Json(Self { data })
    }
}

#[derive(Serialize)]
pub(super) struct Status {
    enabled: bool,
    hostname: String,
    collected_at: Option<DateTime<Utc>>,
}

impl Status {
    pub(super) fn configured(host: &dyn Host, collected_at: Option<DateTime<Utc>>) -> Self {
        Self {
            enabled: true,
            collected_at,
            ..Self::unconfigured(host)
        }
    }

    pub(super) fn unconfigured(host: &dyn Host) -> Self {
        Self {
            enabled: false,
            hostname: format!("collector.ai-router.{}", host.domain_suffix()),
            collected_at: None,
        }
    }
}

pub(super) async fn status(host: Inject<dyn Host>) -> HostResult<Json<Data<Status>>> {
    let status = if configured(&*host).await? {
        let collected_at = snapshot::read(&*host)
            .await?
            .map(|snapshot| snapshot.collected_at);
        Status::configured(&*host, collected_at)
    } else {
        Status::unconfigured(&*host)
    };
    Ok(Data::json(status))
}

pub(super) async fn configured(host: &dyn Host) -> HostResult<bool> {
    host.database()?
        .query("SELECT EXISTS (SELECT 1 FROM ai_router_setups WHERE id = 1)")
        .scalar::<i64>()
        .await
        .map(|exists| exists == Some(1))
        .map_err(database_error)
}

pub(super) async fn read_snapshot(host: &dyn Host) -> HostResult<Option<Snapshot>> {
    if !configured(host).await? {
        return Err(not_configured());
    }
    snapshot::read(host).await
}

fn not_configured() -> Refusal {
    Refusal::conflict("ai_router.disabled", "The AI Router has not been set up.")
}

#[derive(Serialize)]
pub(super) struct ProviderView {
    provider: Provider,
    accounts: Vec<AccountView>,
    windows: Vec<Window>,
}

impl From<Pool> for ProviderView {
    fn from(pool: Pool) -> Self {
        Self {
            provider: pool.provider,
            accounts: pool.accounts.into_iter().map(AccountView::from).collect(),
            windows: pool.windows,
        }
    }
}

#[derive(Serialize)]
pub(super) struct AccountView {
    id: String,
    provider: Provider,
    label: String,
    disabled: bool,
    status: AccountStatus,
    windows: Vec<Window>,
    success: u64,
    failed: u64,
}

impl From<Account> for AccountView {
    fn from(account: Account) -> Self {
        Self {
            id: account.id,
            provider: account.provider,
            label: account.label,
            disabled: account.disabled,
            status: account.status,
            windows: account.windows,
            success: account.success,
            failed: account.failed,
        }
    }
}

pub(super) async fn providers(host: Inject<dyn Host>) -> HostResult<Json<Data<Vec<ProviderView>>>> {
    let providers = read_snapshot(&*host)
        .await?
        .map_or_else(Vec::new, |snapshot| {
            snapshot
                .providers
                .into_iter()
                .map(ProviderView::from)
                .collect()
        });
    Ok(Data::json(providers))
}

pub(super) async fn provider(
    host: Inject<dyn Host>,
    Path(name): Path<String>,
) -> HostResult<Json<Data<ProviderView>>> {
    let requested = aliases::provider(&name);
    let pool = read_snapshot(&*host)
        .await?
        .and_then(|snapshot| {
            snapshot
                .providers
                .into_iter()
                .find(|p| Some(p.provider) == requested)
        })
        .ok_or_else(|| Refusal::new(404, "resource.not_found", "The provider was not found."))?;
    Ok(Data::json(pool.into()))
}

#[derive(Default, Serialize)]
pub(super) struct Models {
    data: Vec<Model>,
    catalog: Catalog,
    released: Released,
}

impl From<Option<Snapshot>> for Models {
    fn from(value: Option<Snapshot>) -> Self {
        value.map_or_else(Self::default, |s| Self {
            data: s.models,
            catalog: s.catalog,
            released: s.released.unwrap_or_default(),
        })
    }
}

pub(super) async fn models(host: Inject<dyn Host>) -> HostResult<Json<Models>> {
    Ok(Json(read_snapshot(&*host).await?.into()))
}

pub(super) async fn pin(
    host: Inject<dyn Host>,
    collector: Inject<Collector>,
    body: Bytes,
) -> HostResult<Json<Models>> {
    if !configured(&*host).await? {
        return Err(not_configured());
    }
    let _lock = host.try_lock(SLUG, LOCK_KEY)?;
    let pin = Pin::parse(&body)?;
    Ok(Json(collector.publisher().pin(&*host, &pin).await?.into()))
}

pub(super) async fn release(
    host: Inject<dyn Host>,
    collector: Inject<Collector>,
    body: Bytes,
) -> HostResult<Json<Models>> {
    if !configured(&*host).await? {
        return Err(not_configured());
    }
    let _lock = host.try_lock(SLUG, LOCK_KEY)?;
    let release = Release::parse(&body)?;
    let released = collector.publisher().release(&*host, &release).await?;
    Ok(Json(released.into()))
}

/// The approved versions the families do not run yet ([`orbit_extension::Extension::unreleased_models`]). A provider the
/// router offers nothing of has no account here, so its families wait for one.
pub(super) async fn unreleased(models: &ApprovedModels) -> HostResult<Option<Vec<ApprovedModel>>> {
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(database_error)?;
    if !host.extension_enabled(SLUG).await? || !configured(&*host).await? {
        return Ok(None);
    }
    let snapshot = snapshot::read(&*host).await?.ok_or_else(|| {
        Refusal::new(
            503,
            "ai_router.snapshot_unavailable",
            "AI Router has collected no models yet.",
        )
    })?;
    Ok(Some(snapshot.unreleased(models)))
}

/// The configured router's URL, which holds no credentials ([`orbit_extension::Extension::ai_router_url`]).
pub(super) async fn router_url() -> HostResult<Option<String>> {
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(database_error)?;
    if !host.extension_enabled(SLUG).await? {
        return Ok(None);
    }
    host.database()?
        .query("SELECT router_url FROM ai_router_setups WHERE id = 1")
        .scalar::<String>()
        .await
        .map_err(database_error)
}

/// Releases one approved version ([`orbit_extension::Extension::release_model`]).
pub(super) async fn release_approved(model: &ApprovedModel) -> HostResult<bool> {
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(database_error)?;
    let collector = laravel::resolve::<Collector>()
        .await
        .map_err(database_error)?;
    if !model.offered {
        collector.request_refresh();
        return Ok(false);
    }
    let _lock = host.lock(SLUG, LOCK_KEY).await?;
    let release = Release {
        provider: model.provider.clone(),
        family: model.family.clone(),
        model: model.model.clone(),
    };
    match collector.publisher().release(&*host, &release).await {
        Ok(_) => Ok(true),
        // The router stopped offering it since the caller looked.
        Err(refusal) if refusal.status == 422 => {
            collector.request_refresh();
            Ok(false)
        }
        Err(refusal) => Err(refusal),
    }
}

pub(super) async fn enable(
    host: Inject<dyn Host>,
    collector: Inject<Collector>,
    Path(id): Path<String>,
) -> HostResult<Json<Data<AccountView>>> {
    switch_account(&*host, &collector, &id, AccountSwitch::Enable).await
}

pub(super) async fn disable(
    host: Inject<dyn Host>,
    collector: Inject<Collector>,
    Path(id): Path<String>,
) -> HostResult<Json<Data<AccountView>>> {
    switch_account(&*host, &collector, &id, AccountSwitch::Disable).await
}

async fn switch_account(
    host: &dyn Host,
    collector: &Collector,
    id: &str,
    switch: AccountSwitch,
) -> HostResult<Json<Data<AccountView>>> {
    let _lock = host.try_lock(SLUG, LOCK_KEY)?;
    let config = load_config(host).await?.ok_or_else(not_configured)?;
    let mut account = snapshot::read(host)
        .await?
        .and_then(|snapshot| {
            snapshot
                .accounts
                .into_iter()
                .find(|account| account.id == id)
        })
        .ok_or_else(account_missing)?;
    Management::new(&config)
        .map_err(upstream_error)?
        .switch_account(&account, switch)
        .await
        .map_err(upstream_error)?;
    collector.request_refresh();

    // The response confirms the switch. Quota stays at the last collected values until the next collection.
    account.disabled = switch.disabled();
    account.status = switch.status();
    Ok(Data::json(account.into()))
}

fn upstream_error(error: FetchError) -> Refusal {
    match error {
        FetchError::AccountMissing => account_missing(),
        _ => Refusal::new(
            502,
            "ai_router.upstream_failed",
            "CLIProxyAPI could not change the account state.",
        ),
    }
}

fn account_missing() -> Refusal {
    Refusal::new(404, "resource.not_found", "The account was not found.")
}
