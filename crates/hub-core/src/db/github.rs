//! The Hub's GitHub App (Orbit's `GitHubAppStore`): one App with its encrypted private key and webhook secret,
//! the last installation list read from GitHub, and at most one pending registration.

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use laravel::db::Row;
use serde::{Deserialize, Serialize};

use super::{Encrypted, Result, encrypt, opt_time, sql, time, ts};

/// The public paths on a managed GitHub webhook Route.
pub const WEBHOOK_PATH: &str = "/api/v1/github/webhook";
pub const CI_RUNNER_LEASE_PATH: &str = "/api/v1/ci/runner-lease";

/// Subscriptions needed by each worker and by the App readiness view. The workers check only their own list; the
/// view requires [`APP_EVENTS`].
pub const RELEASE_EVENTS: &[&str] = &["check_suite", "check_run", "release"];
pub const AUTO_DEPLOY_EVENTS: &[&str] = &["push", "check_suite", "check_run", "status"];
/// Events that keep the Hub pull request projection live without waiting for reconciliation.
pub const PR_EVENTS: &[&str] = &[
    "pull_request",
    "check_suite",
    "check_run",
    "status",
    "pull_request_review",
    "pull_request_review_comment",
    "pull_request_review_thread",
    "issue_comment",
];
/// Every event Orbit handles: deployments, releases, the merge queue, pull request feedback and the visibility of repositories. The App manifest
/// subscribes to exactly this list, and the readiness view requires all of it.
pub const APP_EVENTS: &[&str] = &[
    "push",
    "check_suite",
    "check_run",
    "status",
    "release",
    "pull_request",
    "merge_group",
    "pull_request_review",
    "pull_request_review_comment",
    "pull_request_review_thread",
    "issue_comment",
    "repository",
];

/// Events GitHub has yet to confirm for this worker.
pub fn missing_events<'a>(observed: Option<&[String]>, required: &'a [&str]) -> Vec<&'a str> {
    required
        .iter()
        .copied()
        .filter(|event| !observed.is_some_and(|events| events.iter().any(|e| e == event)))
        .collect()
}

/// Who owns the App registration on GitHub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerType {
    User,
    Organization,
}

impl OwnerType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Organization => "organization",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        match s {
            "user" => Ok(Self::User),
            "organization" => Ok(Self::Organization),
            other => Err(laravel::Error::msg(format!(
                "stored GitHub App owner type {other:?}"
            ))),
        }
    }
}

/// The App's public identity, as GitHub reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub app_id: i64,
    pub slug: String,
    pub name: String,
    pub owner: String,
    pub owner_type: OwnerType,
    pub url: String,
}

/// The stored App. The key and the webhook secret stay encrypted until a caller reads them.
pub struct App {
    pub identity: Identity,
    pub private_key: Encrypted<String>,
    pub webhook_secret: Option<Encrypted<String>>,
    pub webhook_domain: Option<String>,
    pub webhook_route_id: Option<i64>,
    pub webhook_configured_at: Option<DateTime<Utc>>,
    pub webhook_events: Option<Vec<String>>,
    pub installations: Option<Vec<Installation>>,
    pub observed_at: Option<DateTime<Utc>>,
}

impl std::fmt::Debug for App {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("App")
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

/// One installation of the App, as `github:app:show` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installation {
    pub id: i64,
    pub account: String,
    #[serde(rename = "type")]
    pub account_type: OwnerType,
    pub repositories: RepositorySelection,
    pub suspended: bool,
}

/// Whether an installation covers all of an account's repositories or a selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepositorySelection {
    All,
    Selected,
}

const APP_COLUMNS: &str = "SELECT app_id, slug, name, owner, owner_type, url, private_key, webhook_secret, installations, observed_at, webhook_domain, webhook_route_id, webhook_configured_at, webhook_events FROM github_app WHERE id = 1";

fn app_row(r: &Row) -> Result<App> {
    let installations = r
        .try_get::<Option<String>>(8)?
        .map(|text| {
            serde_json::from_str(&text)
                .map_err(|e| laravel::Error::msg(format!("stored GitHub App installations: {e}")))
        })
        .transpose()?;
    Ok(App {
        identity: Identity {
            app_id: r.try_get(0)?,
            slug: r.try_get(1)?,
            name: r.try_get(2)?,
            owner: r.try_get(3)?,
            owner_type: OwnerType::parse(&r.try_get::<String>(4)?)?,
            url: r.try_get(5)?,
        },
        private_key: r.try_get::<Encrypted<String>>(6)?,
        webhook_secret: r.try_get::<Option<Encrypted<String>>>(7)?,
        installations,
        observed_at: opt_time(r, 9)?,
        webhook_domain: r.try_get(10)?,
        webhook_route_id: r.try_get(11)?,
        webhook_configured_at: opt_time(r, 12)?,
        webhook_events: decode_events(r.try_get(13)?)?,
    })
}

/// The App, when the Hub has one.
pub async fn app() -> Result<Option<App>> {
    sql(APP_COLUMNS)?
        .select_one()
        .await?
        .as_ref()
        .map(app_row)
        .transpose()
}

fn decode_events(stored: Option<String>) -> Result<Option<Vec<String>>> {
    stored
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| laravel::Error::msg(format!("GitHub App webhook events: {e}")))
}

fn encode_events(events: Option<&[String]>) -> Result<Option<String>> {
    events
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| laravel::Error::msg(format!("GitHub App webhook events: {e}")))
}

/// Whether a signing secret and every required subscription are present.
pub async fn webhook_events_ready(required: &[&str]) -> Result<bool> {
    let Some(row) =
        sql("SELECT webhook_events FROM github_app WHERE id = 1 AND webhook_secret IS NOT NULL")?
            .select_one()
            .await?
    else {
        return Ok(false);
    };
    let events = decode_events(row.try_get(0)?)?;
    Ok(events.is_some() && missing_events(events.as_deref(), required).is_empty())
}

/// Updates the App's observed subscriptions and wakes workers when their input changes.
pub async fn observe_webhook_events(app_id: i64, events: Option<&[String]>) -> Result<()> {
    let stored = encode_events(events)?;
    crate::db::transaction(async |_| {
        let changed = sql("UPDATE github_app SET webhook_events = ?2
          WHERE id = 1 AND app_id = ?1 AND webhook_events IS NOT ?2")?
        .bind(app_id)
        .bind(stored)
        .update()
        .await?;
        if changed != 0 {
            wake_webhook_workers().await?;
        }
        Ok(())
    })
    .await
}

async fn wake_webhook_workers() -> Result<()> {
    laravel::db::after_commit(|| async {
        if let Ok(state) = laravel::container::resolve::<crate::AppState>().await
            && let Some(changed) = state.hooks.github_webhook_changed
        {
            changed().await;
        }
        Ok(())
    })
    .await
}

/// Stores the App and drops any pending registration. Answers false when the Hub already has an App.
pub async fn insert_app(
    identity: &Identity,
    private_key: &str,
    webhook_secret: Option<&str>,
    webhook_events: Option<&[String]>,
    now: DateTime<Utc>,
) -> Result<bool> {
    let key = encrypt(private_key.to_owned()).await?;
    let secret = match webhook_secret {
        Some(s) => Some(encrypt(s.to_owned()).await?),
        None => None,
    };
    let events = encode_events(webhook_events)?;
    crate::db::transaction(async |_| {
        if app().await?.is_some() {
            return Ok(false);
        }
        sql("INSERT INTO github_app (id, app_id, slug, name, owner, owner_type, url, private_key, webhook_secret, webhook_events, created_at)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)")?
        .bind(identity.app_id)
        .bind(&identity.slug)
        .bind(&identity.name)
        .bind(&identity.owner)
        .bind(identity.owner_type.as_str())
        .bind(&identity.url)
        .bind(&key)
        .bind(&secret)
        .bind(events)
        .bind(ts(now))
        .update()
        .await?;
        sql("DELETE FROM github_app_registration")?.update().await?;
        wake_webhook_workers().await?;
        Ok(true)
    })
    .await
}

/// Deletes the App, its observation and any pending registration when an App is stored. Answers the App that was
/// stored, or `None` without touching a pending registration.
pub async fn delete_app() -> Result<Option<App>> {
    crate::db::transaction(async |_| {
        let Some(app) = app().await? else {
            return Ok(None);
        };
        sql("DELETE FROM github_app")?.update().await?;
        sql("DELETE FROM github_webhook_deliveries")?
            .update()
            .await?;
        sql("DELETE FROM github_app_registration")?.update().await?;
        wake_webhook_workers().await?;
        Ok(Some(app))
    })
    .await
}

/// Stores the active webhook binding and encrypts the signing secret with the current APP_KEY.
pub async fn set_webhook(
    app_id: i64,
    secret: &str,
    domain: &str,
    route_id: i64,
    configured_at: DateTime<Utc>,
) -> Result<()> {
    write_webhook(
        app_id,
        Some(secret),
        Some(domain),
        Some(route_id),
        Some(configured_at),
    )
    .await
}

/// Removes the App's signing secret and managed webhook binding.
pub async fn clear_webhook(app_id: i64) -> Result<()> {
    write_webhook(app_id, None, None, None, None).await
}

/// Restores the previous binding, including Apps registered with a secret before managed Routes.
pub async fn restore_webhook(app: &App) -> Result<()> {
    write_webhook(
        app.identity.app_id,
        app.webhook_secret.as_ref().map(|secret| secret.as_str()),
        app.webhook_domain.as_deref(),
        app.webhook_route_id,
        app.webhook_configured_at,
    )
    .await
}

async fn write_webhook(
    app_id: i64,
    secret: Option<&str>,
    domain: Option<&str>,
    route_id: Option<i64>,
    configured_at: Option<DateTime<Utc>>,
) -> Result<()> {
    let secret = match secret {
        Some(secret) => Some(encrypt(secret.to_owned()).await?),
        None => None,
    };
    let changed = sql(
        "UPDATE github_app SET webhook_secret = ?2, webhook_domain = ?3,
            webhook_route_id = ?4, webhook_configured_at = ?5 WHERE id = 1 AND app_id = ?1",
    )?
    .bind(app_id)
    .bind(&secret)
    .bind(domain)
    .bind(route_id)
    .bind(configured_at.map(ts))
    .update()
    .await?;
    if changed == 0 {
        return Err(laravel::Error::msg(
            "GitHub App changed during webhook configuration",
        ));
    }
    wake_webhook_workers().await
}

/// Whether a signed delivery has already finished successfully.
pub async fn has_delivery(guid: &str) -> Result<bool> {
    Ok(
        sql("SELECT 1 FROM github_webhook_deliveries WHERE guid = ?1")?
            .bind(guid)
            .scalar::<i64>()
            .await?
            .is_some(),
    )
}

/// Records a successful delivery and retains at most 2,000 deliveries from the last 30 days.
pub async fn record_delivery(
    guid: &str,
    delivery_id: Option<i64>,
    event: &str,
    received_at: DateTime<Utc>,
) -> Result<()> {
    // Use fixed precision so SQLite sorts these timestamps chronologically, including whole seconds.
    let stamp = |t: DateTime<Utc>| t.to_rfc3339_opts(SecondsFormat::Nanos, true);
    crate::db::transaction(async |_| {
        // A handler can finish after the App or its webhook is removed.
        sql(
            "INSERT INTO github_webhook_deliveries (guid, delivery_id, event, received_at)
             SELECT ?1, ?2, ?3, ?4 FROM github_app WHERE id = 1 AND webhook_secret IS NOT NULL
             ON CONFLICT (guid) DO NOTHING",
        )?
        .bind(guid)
        .bind(delivery_id)
        .bind(event)
        .bind(stamp(received_at))
        .update()
        .await?;
        sql(
            "DELETE FROM github_webhook_deliveries WHERE received_at < ?1 OR guid IN (
                SELECT guid FROM github_webhook_deliveries
                ORDER BY received_at DESC, guid DESC LIMIT -1 OFFSET 2000
            )",
        )?
        .bind(stamp(received_at - TimeDelta::days(30)))
        .update()
        .await?;
        Ok(())
    })
    .await
}

/// Stores an installation list read for App `app_id`. A list read for an App the Hub no longer has is dropped.
pub async fn observe(
    app_id: i64,
    installations: &[Installation],
    now: DateTime<Utc>,
) -> Result<bool> {
    let text = serde_json::to_string(installations)
        .map_err(|e| laravel::Error::msg(format!("GitHub App installations: {e}")))?;
    let changed = sql(
        "UPDATE github_app SET installations = ?2, observed_at = ?3 WHERE id = 1 AND app_id = ?1",
    )?
    .bind(app_id)
    .bind(text)
    .bind(ts(now))
    .update()
    .await?;
    Ok(changed > 0)
}

/// One pending registration: what the manifest page sends to GitHub, and until when the redirect may come back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    /// SHA-256 of the random state, hex.
    pub state_hash: String,
    pub name: String,
    pub owner: Option<String>,
    pub hub_url: String,
    pub webhook_url: Option<String>,
    pub expires_at: DateTime<Utc>,
}

/// The pending registration, when there is one.
pub async fn registration() -> Result<Option<Registration>> {
    sql("SELECT state_hash, name, owner, hub_url, webhook_url, expires_at FROM github_app_registration WHERE id = 1")?
        .select_one()
        .await?
        .as_ref()
        .map(|r| {
            Ok(Registration {
                state_hash: r.try_get(0)?,
                name: r.try_get(1)?,
                owner: r.try_get(2)?,
                hub_url: r.try_get(3)?,
                webhook_url: r.try_get(4)?,
                expires_at: time(r, 5)?,
            })
        })
        .transpose()
}

/// Starts a registration, replacing any earlier one: only the newest browser flow can complete.
pub async fn begin_registration(r: &Registration) -> Result<()> {
    sql("INSERT INTO github_app_registration (id, state_hash, name, owner, hub_url, webhook_url, expires_at)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (id) DO UPDATE SET state_hash = ?1, name = ?2, owner = ?3, hub_url = ?4, webhook_url = ?5, expires_at = ?6")?
    .bind(&r.state_hash)
    .bind(&r.name)
    .bind(r.owner.as_deref())
    .bind(&r.hub_url)
    .bind(r.webhook_url.as_deref())
    .bind(ts(r.expires_at))
    .update()
    .await?;
    Ok(())
}

/// Consumes the registration whose state hashes to `state_hash` and has not expired at `now`, once. Answers it, or
/// None when no such registration is pending or the Hub already has an App.
pub async fn take_registration(
    state_hash: &str,
    now: DateTime<Utc>,
) -> Result<Option<Registration>> {
    crate::db::transaction(async |_| {
        let Some(r) = registration().await? else {
            return Ok(None);
        };
        if app().await?.is_some()
            || r.expires_at <= now
            || !crate::api::constant_time_eq(r.state_hash.as_bytes(), state_hash.as_bytes())
        {
            return Ok(None);
        }
        sql("DELETE FROM github_app_registration")?.update().await?;
        Ok(Some(r))
    })
    .await
}

/// The GitHub App repository of a development Instance assigned to the authenticated node.
pub async fn instance_repository(node: &str, instance_id: i64) -> Result<Option<String>> {
    sql("SELECT p.repository_identity FROM instances i JOIN projects p ON p.id = i.project_id
        WHERE i.id = ? AND i.node = (SELECT id FROM nodes WHERE name = ?) AND i.kind = 'development' AND i.status IN ('creating', 'active')
        AND NOT EXISTS (SELECT 1 FROM instance_restricted_guests r WHERE r.instance_id = i.id)
        AND p.source_access = 'github_app' AND p.repository_identity LIKE 'github.com/%'")?
    .bind(instance_id)
    .bind(node)
    .select_one()
    .await?
    .map(|row| row.try_get(0))
    .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[laravel::test(app = crate::testing::testing)]
    async fn successful_delivery_history_is_bounded_by_age_and_count() {
        let now = Utc::now();
        let identity = Identity {
            app_id: 1,
            slug: "orbit".into(),
            name: "Orbit".into(),
            owner: "orbit".into(),
            owner_type: OwnerType::Organization,
            url: "https://github.com/apps/orbit".into(),
        };
        assert!(
            insert_app(&identity, "fixture-key", Some("fixture-secret"), None, now)
                .await
                .unwrap()
        );
        record_delivery("expired", None, "push", now - TimeDelta::days(32))
            .await
            .unwrap();
        record_delivery("recent", Some(1), "push", now - TimeDelta::days(1))
            .await
            .unwrap();
        assert!(!has_delivery("expired").await.unwrap());
        assert!(has_delivery("recent").await.unwrap());

        sql(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 2000)
             INSERT INTO github_webhook_deliveries (guid, event, received_at)
             SELECT 'fixture-' || i, 'push', ?1 FROM n",
        )
        .unwrap()
        .bind((now - TimeDelta::minutes(1)).to_rfc3339_opts(SecondsFormat::Nanos, true))
        .update()
        .await
        .unwrap();
        record_delivery("newest", None, "push", now).await.unwrap();
        assert!(!has_delivery("recent").await.unwrap());
        assert!(has_delivery("newest").await.unwrap());
        let count = sql("SELECT COUNT(*) FROM github_webhook_deliveries")
            .unwrap()
            .scalar::<i64>()
            .await
            .unwrap();
        assert_eq!(count, Some(2000));
    }
}
