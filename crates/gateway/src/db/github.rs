//! The Gateway's GitHub App (Orbit's `GitHubAppStore`): one App with its encrypted private key and webhook secret,
//! the last installation list read from GitHub, and at most one pending registration.

use chrono::{DateTime, Utc};
use laravel::db::AnyRow;
use serde::{Deserialize, Serialize};

use super::{Encrypted, Result, encrypt, opt_time, sql, time, ts};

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

const APP_COLUMNS: &str = "SELECT app_id, slug, name, owner, owner_type, url, private_key, webhook_secret, installations, observed_at FROM github_app WHERE id = 1";

fn app_row(r: &AnyRow) -> Result<App> {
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
    })
}

/// The App, when the Gateway has one.
pub async fn app() -> Result<Option<App>> {
    sql(APP_COLUMNS)?
        .select_one()
        .await?
        .as_ref()
        .map(app_row)
        .transpose()
}

/// Stores the App and drops any pending registration. Answers false when the Gateway already has an App.
pub async fn insert_app(
    identity: &Identity,
    private_key: &str,
    webhook_secret: Option<&str>,
    now: DateTime<Utc>,
) -> Result<bool> {
    let key = encrypt(private_key.to_owned()).await?;
    let secret = match webhook_secret {
        Some(s) => Some(encrypt(s.to_owned()).await?),
        None => None,
    };
    laravel::db::transaction(async |_| {
        if app().await?.is_some() {
            return Ok(false);
        }
        sql("INSERT INTO github_app (id, app_id, slug, name, owner, owner_type, url, private_key, webhook_secret, created_at)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)")?
        .bind(identity.app_id)
        .bind(&identity.slug)
        .bind(&identity.name)
        .bind(&identity.owner)
        .bind(identity.owner_type.as_str())
        .bind(&identity.url)
        .bind(&key)
        .bind(&secret)
        .bind(ts(now))
        .update()
        .await?;
        sql("DELETE FROM github_app_registration")?.update().await?;
        Ok(true)
    })
    .await
}

/// Deletes the App, its observation and any pending registration when an App is stored. Answers the App that was
/// stored, or `None` without touching a pending registration.
pub async fn delete_app() -> Result<Option<App>> {
    laravel::db::transaction(async |_| {
        let Some(app) = app().await? else {
            return Ok(None);
        };
        sql("DELETE FROM github_app")?.update().await?;
        sql("DELETE FROM github_app_registration")?.update().await?;
        Ok(Some(app))
    })
    .await
}

/// Stores an installation list read for App `app_id`. A list read for an App the Gateway no longer has is dropped.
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
    pub gateway_url: String,
    pub webhook_url: Option<String>,
    pub expires_at: DateTime<Utc>,
}

/// The pending registration, when there is one.
pub async fn registration() -> Result<Option<Registration>> {
    sql("SELECT state_hash, name, owner, gateway_url, webhook_url, expires_at FROM github_app_registration WHERE id = 1")?
        .select_one()
        .await?
        .as_ref()
        .map(|r| {
            Ok(Registration {
                state_hash: r.try_get(0)?,
                name: r.try_get(1)?,
                owner: r.try_get(2)?,
                gateway_url: r.try_get(3)?,
                webhook_url: r.try_get(4)?,
                expires_at: time(r, 5)?,
            })
        })
        .transpose()
}

/// Starts a registration, replacing any earlier one: only the newest browser flow can complete.
pub async fn begin_registration(r: &Registration) -> Result<()> {
    sql("INSERT INTO github_app_registration (id, state_hash, name, owner, gateway_url, webhook_url, expires_at)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (id) DO UPDATE SET state_hash = ?1, name = ?2, owner = ?3, gateway_url = ?4, webhook_url = ?5, expires_at = ?6")?
    .bind(&r.state_hash)
    .bind(&r.name)
    .bind(r.owner.as_deref())
    .bind(&r.gateway_url)
    .bind(r.webhook_url.as_deref())
    .bind(ts(r.expires_at))
    .update()
    .await?;
    Ok(())
}

/// Consumes the registration whose state hashes to `state_hash` and has not expired at `now`, once. Answers it, or
/// None when no such registration is pending or the Gateway already has an App.
pub async fn take_registration(
    state_hash: &str,
    now: DateTime<Utc>,
) -> Result<Option<Registration>> {
    laravel::db::transaction(async |_| {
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

/// A running dev Instance of a `github_app` Project on github.com: the refresher keeps a token in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenHolder {
    pub instance_id: i64,
    pub node: String,
    /// The Project's repository identity, `github.com/owner/name`.
    pub repository: String,
}

/// Every active dev Instance with a container whose Project reads its github.com repository through the App.
pub async fn token_holders() -> Result<Vec<TokenHolder>> {
    sql("SELECT i.id, i.node, p.repository_identity FROM instances i JOIN projects p ON p.id = i.project_id
        WHERE i.kind = 'development' AND i.status = 'active' AND i.container IS NOT NULL
        AND p.source_access = 'github_app' AND p.repository_identity LIKE 'github.com/%' ORDER BY i.id")?
    .select()
    .await?
    .iter()
    .map(|r| {
        Ok(TokenHolder {
            instance_id: r.try_get(0)?,
            node: r.try_get(1)?,
            repository: r.try_get(2)?,
        })
    })
    .collect()
}
