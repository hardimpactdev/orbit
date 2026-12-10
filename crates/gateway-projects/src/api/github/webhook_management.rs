//! Manages the App's public Route and replays failed webhook deliveries on demand.

use std::{collections::HashMap, net::IpAddr, time::Duration};

use axum::{
    body::Bytes,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, TimeDelta, Utc};
use laravel::container::Inject;
use orbit_gateway_core::state::{GitHubWebhookCleanup, GitHubWebhookRoute};
use serde::{Deserialize, Serialize};

use super::{app_missing, stored_app, valid_webhook_secret, view};
use crate::{
    AppState, access,
    api::{ApiError, ApiResult, data},
    db::{self, github as gdb},
    github::{self, Credentials, webhooks},
    locks::{Claim, Key, ResourceKind},
    validation::domain::normalize_domain,
};

const EVENT_REFRESH_PERIOD: Duration = Duration::from_secs(5 * 60);
const ROUTE_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_PAGES: usize = 5;
const MAX_REPLAYS: usize = 50;
const MAX_FAILED_ATTEMPTS: usize = 3;

pub(super) fn configure_claim(state: &AppState) -> ApiResult<Claim> {
    state
        .locks
        .try_claim([Key::new(ResourceKind::GitHubWebhook, "app")])
        .map_err(|_| ApiError::conflict("github.webhook_busy", "The App webhook is being changed."))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetBody {
    domain: String,
    node: Option<String>,
    webhook_secret: Option<String>,
    sync_github: Option<bool>,
}

pub(super) async fn set(state: Inject<AppState>, body: Bytes) -> ApiResult<Response> {
    let body: SetBody = serde_json::from_slice(&body).map_err(|_| {
        ApiError::validation(
            "body",
            "body must be {domain, node?, webhook_secret?, sync_github?}",
        )
    })?;
    if body.sync_github == Some(false) && body.webhook_secret.is_none() {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
            "The request data is invalid.",
        )
        .with_details(serde_json::json!({
            "webhook_secret": ["Provide webhook_secret when sync_github is false."]
        })));
    }
    // The local binding and GitHub update must settle even if the caller disconnects during the PATCH.
    laravel::task::spawn(async move { set_webhook(&state, body).await })
        .await
        .map_err(|_| ApiError::from_status(StatusCode::INTERNAL_SERVER_ERROR))?
}

async fn set_webhook(state: &AppState, body: SetBody) -> ApiResult<Response> {
    let _claim = configure_claim(state)?;
    let app = stored_app().await?.ok_or_else(app_missing)?;
    validate_domain(state, &body.domain).await?;
    let node = ingress_node(state, body.node).await?;
    let gateway = gateway_address(state).await?;
    let secret = match body.webhook_secret {
        Some(secret) if valid_webhook_secret(&secret) => secret,
        Some(_) => {
            return Err(ApiError::validation(
                "webhook_secret",
                "webhook_secret must be 16-256 printable characters without spaces",
            ));
        }
        None => crate::secret::random(48)
            .map_err(|_| ApiError::from_status(StatusCode::INTERNAL_SERVER_ERROR))?,
    };
    let create = state
        .hooks
        .create_github_webhook_route
        .ok_or_else(route_unavailable)?;
    let url = webhook_url(&body.domain);
    let GitHubWebhookRoute {
        id: route,
        operation,
        previous,
    } = create(state, body.domain.clone(), node, gateway).await?;
    let new_route = app.webhook_route_id != Some(route);
    if let Some(operation) = operation {
        let settled =
            orbit_gateway_core::operations::wait_settled(state, operation.id, ROUTE_TIMEOUT).await;
        match settled {
            Ok(outcome) if outcome.status == db::Status::Succeeded => {}
            Ok(outcome) => {
                if new_route {
                    cleanup_route(state, route).await;
                }
                return Err(ApiError::conflict(
                    "github.webhook_route_failed",
                    format!("Route Operation {} failed.", outcome.id),
                ));
            }
            Err(error) => {
                if new_route {
                    cleanup_route(state, route).await;
                }
                return Err(error);
            }
        }
    }

    let configured_at = app.webhook_configured_at.unwrap_or_else(Utc::now);
    if gdb::set_webhook(
        app.identity.app_id,
        &secret,
        &body.domain,
        route,
        configured_at,
    )
    .await
    .is_err()
    {
        rollback_route(state, route, new_route, previous).await;
        // Keep database diagnostics away from the signing secret and its ciphertext.
        tracing::error!("Could not store GitHub webhook configuration");
        return Err(ApiError::from_status(StatusCode::INTERNAL_SERVER_ERROR));
    }
    if body.sync_github.unwrap_or(true) {
        let credentials =
            Credentials::new(app.identity.app_id, app.private_key.as_str().to_owned());
        if webhooks::update_hook_config(&state.github_api, &credentials, &url, &secret)
            .await
            .is_err()
        {
            if gdb::restore_webhook(&app).await.is_err() {
                tracing::error!("Could not restore the previous GitHub webhook configuration");
            }
            rollback_route(state, route, new_route, previous).await;
            return Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                "github.unavailable",
                "The Gateway could not update the App webhook on GitHub.",
            ));
        }
        refresh_webhook_events(state, &credentials).await;
    }
    destroy_routes(state, GitHubWebhookCleanup::Except(route)).await?;

    Ok(no_store(view(stored_app().await?.as_ref(), Utc::now())))
}

fn no_store(value: serde_json::Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], data(value)).into_response()
}

pub(super) fn webhook_url(domain: &str) -> String {
    format!("https://{domain}{}", gdb::WEBHOOK_PATH)
}

async fn validate_domain(state: &AppState, domain: &str) -> ApiResult<()> {
    let invalid = || ApiError::validation("domain", "Use a lowercase public DNS hostname.");
    if normalize_domain(domain).as_deref() != Some(domain) {
        return Err(invalid());
    }
    // A numeric final label can also be interpreted as an IPv4 literal in a URL.
    let tld = domain.rsplit('.').next().unwrap_or_default();
    if !tld.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        || domain.parse::<IpAddr>().is_ok()
    {
        return Err(invalid());
    }
    let under = |suffix: &str| {
        domain == suffix
            || domain
                .strip_suffix(suffix)
                .is_some_and(|p| p.ends_with('.'))
    };
    if [
        "orbit",
        "omega",
        "test",
        "prod",
        "localhost",
        "local",
        "internal",
        "invalid",
        "onion",
        "home.arpa",
    ]
    .into_iter()
    .chain(std::iter::once(state.domain_suffix.as_ref()))
    .any(under)
        || db::clusters::list()
            .await?
            .iter()
            .filter_map(|cluster| cluster.tld.as_deref())
            .any(under)
        || db::vpn::settings()
            .await?
            .is_some_and(|vpn| vpn.imported_domains.iter().any(|suffix| under(suffix)))
    {
        return Err(invalid());
    }
    Ok(())
}

async fn ingress_node(state: &AppState, named: Option<String>) -> ApiResult<String> {
    let unavailable = || {
        ApiError::conflict(
            "github.ingress_unavailable",
            "Choose an online node with the active ingress role.",
        )
    };
    if let Some(node) = named {
        if state.presence.is_online(&node) && db::access::has_active_role(&node, "ingress").await? {
            return Ok(node);
        }
        return Err(unavailable());
    }
    let rows = db::sql(
        "SELECT node FROM node_roles WHERE role = 'ingress' AND status = 'active' LIMIT 2",
    )?
    .select()
    .await?;
    if let [row] = rows.as_slice() {
        let node: String = row.try_get(0)?;
        if state.presence.is_online(&node) {
            return Ok(node);
        }
    }
    Err(unavailable())
}

async fn gateway_address(state: &AppState) -> ApiResult<IpAddr> {
    let node = access::gateway_node(state).await?;
    if let Some(node) = node
        && let Some(gateway) = db::get_node(&node).await?
        && let Some(ip) = gateway.wireguard_ip.as_deref()
        && let Some(address) = access::WireGuardNetwork::configured().address(ip)
    {
        return Ok(address);
    }
    Err(ApiError::conflict(
        "github.gateway_unavailable",
        "The active gateway node needs a WireGuard address.",
    ))
}

fn route_unavailable() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "github.webhook_route_unavailable",
        "The Gateway cannot manage the App webhook Route.",
    )
}

async fn cleanup_route(state: &AppState, route: i64) {
    if destroy_routes(state, GitHubWebhookCleanup::Only(route))
        .await
        .is_err()
    {
        tracing::error!(route, "Could not remove the GitHub App webhook Route");
    }
}

async fn rollback_route(
    state: &AppState,
    route: i64,
    new_route: bool,
    previous: Option<db::routes::Route>,
) {
    if new_route {
        cleanup_route(state, route).await;
    } else if let Some(previous) = previous
        && let Some(restore) = state.hooks.restore_github_webhook_route
        && restore(state, previous).await.is_err()
    {
        tracing::error!(route, "Could not restore the previous webhook Route");
    }
}

pub(super) async fn destroy_routes(
    state: &AppState,
    cleanup: GitHubWebhookCleanup,
) -> ApiResult<()> {
    let destroy = state
        .hooks
        .destroy_github_webhook_routes
        .ok_or_else(route_unavailable)?;
    destroy(state, cleanup).await
}

pub(super) async fn delete(state: Inject<AppState>) -> ApiResult {
    let _claim = configure_claim(&state)?;
    let app = stored_app().await?.ok_or_else(app_missing)?;
    destroy_routes(&state, GitHubWebhookCleanup::All).await?;
    gdb::clear_webhook(app.identity.app_id).await?;
    Ok(data(view(stored_app().await?.as_ref(), Utc::now())))
}

#[derive(Debug, Default, Serialize)]
pub struct Catchup {
    checked: usize,
    redelivered: usize,
    skipped: usize,
}

pub(super) async fn catchup(state: Inject<AppState>) -> ApiResult {
    Ok(data(catchup_webhooks(&state).await?))
}

pub(super) async fn refresh_webhook_events(state: &AppState, credentials: &Credentials) {
    match github::app_identity(&state.github_api, credentials).await {
        Ok(app) => {
            if let Err(error) =
                gdb::observe_webhook_events(app.identity.app_id, app.events.as_deref()).await
            {
                tracing::warn!(%error, "could not store GitHub App webhook events");
            }
        }
        Err(error) => tracing::warn!(%error, "could not read GitHub App webhook events"),
    }
}

/// Refreshes subscriptions even when no delivery can signal a change to the App settings.
pub async fn observe_webhook_events(state: AppState) {
    use tokio::time::{self, MissedTickBehavior};
    let mut timer = time::interval(EVENT_REFRESH_PERIOD);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        match Credentials::stored().await {
            Ok(credentials) => refresh_webhook_events(&state, &credentials).await,
            Err(github::GitHubError::Missing) => {}
            Err(error) => tracing::warn!(%error, "could not read GitHub App credentials"),
        }
    }
}

/// Catches up once in the application context, without delaying Gateway startup or the presence watch.
pub fn spawn_webhook_catchup(state: AppState) {
    let Ok(mut requested) = state.github_webhook_replays.clone().try_lock_owned() else {
        return;
    };
    laravel::task::spawn(async move {
        if let Err(error) = catchup_once(&state, &mut requested).await {
            tracing::warn!(code = error.code, "GitHub webhook catch-up failed");
        }
    });
}

#[derive(Default)]
struct Attempts {
    succeeded: bool,
    failed: usize,
    latest_failure: Option<webhooks::Delivery>,
}

impl Attempts {
    fn record(&mut self, delivery: webhooks::Delivery) {
        if (200..300).contains(&delivery.status_code) {
            self.succeeded = true;
        } else {
            self.failed += 1;
            if self.latest_failure.as_ref().is_none_or(|previous| {
                (delivery.delivered_at, delivery.id) > (previous.delivered_at, previous.id)
            }) {
                self.latest_failure = Some(delivery);
            }
        }
    }
}

fn catchup_unavailable(_: crate::github::GitHubError) -> ApiError {
    ApiError::new(
        StatusCode::BAD_GATEWAY,
        "github.unavailable",
        "The Gateway could not catch up on App webhook deliveries from GitHub.",
    )
}

/// Replays recent failed App deliveries once. Accepted retries are remembered until they age out.
pub async fn catchup_webhooks(state: &AppState) -> ApiResult<Catchup> {
    let mut requested = state.github_webhook_replays.lock().await;
    catchup_once(state, &mut requested).await
}

async fn catchup_once(
    state: &AppState,
    requested: &mut HashMap<u64, DateTime<Utc>>,
) -> ApiResult<Catchup> {
    let Some(app) = stored_app()
        .await?
        .filter(|app| app.webhook_secret.is_some())
    else {
        requested.clear();
        return Ok(Catchup::default());
    };
    let recent = Utc::now() - TimeDelta::hours(24);
    let cutoff = recent.max(app.webhook_configured_at.unwrap_or(recent));
    requested.retain(|_, time| *time >= cutoff);
    let credentials = Credentials::new(app.identity.app_id, app.private_key.into_inner());
    let mut groups: HashMap<String, Attempts> = HashMap::new();
    let mut cursor = None;
    for _ in 0..MAX_PAGES {
        let page =
            webhooks::list_hook_deliveries(&state.github_api, &credentials, cursor.as_deref())
                .await
                .map_err(catchup_unavailable)?;
        let mut past_cutoff = false;
        for delivery in page.deliveries {
            if delivery.delivered_at < cutoff {
                past_cutoff = true;
                break;
            }
            groups
                .entry(delivery.guid.clone())
                .or_default()
                .record(delivery);
        }
        if past_cutoff || page.next_cursor.is_none() || page.next_cursor == cursor {
            break;
        }
        cursor = page.next_cursor;
    }

    let checked = groups.len();
    let mut failures: Vec<_> = groups
        .into_values()
        .filter(|attempts| !attempts.succeeded && attempts.failed < MAX_FAILED_ATTEMPTS)
        .filter_map(|attempts| attempts.latest_failure)
        .filter(|attempt| !requested.contains_key(&attempt.id))
        .collect();
    failures.sort_unstable_by_key(|attempt| (attempt.delivered_at, attempt.id));

    let mut redelivered = 0;
    for attempt in failures {
        if redelivered == MAX_REPLAYS {
            break;
        }
        if gdb::has_delivery(&attempt.guid).await? {
            continue;
        }
        webhooks::redeliver_hook_delivery(&state.github_api, &credentials, attempt.id)
            .await
            .map_err(catchup_unavailable)?;
        requested.insert(attempt.id, attempt.delivered_at);
        redelivered += 1;
    }
    Ok(Catchup {
        checked,
        redelivered,
        skipped: checked - redelivered,
    })
}
