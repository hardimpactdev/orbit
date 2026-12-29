//! Hub-owned GitHub user OAuth credentials, encrypted personal GitHub auth for non-App projects,
//! single-use PKCE OAuth state tokens, and per-device `can_write_github` grants.
//!
//! Tokens stay encrypted at rest (`Encrypted<String>`) and are never exposed in API responses or
//! broadcast over NATS.

use chrono::{DateTime, Utc};
use laravel::db::Row;
use serde::Serialize;

use super::{Encrypted, Result, encrypt, opt_time, sql, time, ts};
use crate::node_id::NodeId;

/// GitHub App OAuth client credentials stored on Hub (`github_app_oauth`).
pub struct AppOAuthConfig {
    pub client_id: String,
    pub client_secret: Encrypted<String>,
    pub updated_at: DateTime<Utc>,
}

impl std::fmt::Debug for AppOAuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppOAuthConfig")
            .field("client_id", &self.client_id)
            .field("updated_at", &self.updated_at)
            .finish_non_exhaustive()
    }
}

/// Encrypted GitHub App user-to-server OAuth token pair (`ghu_` + `ghr_`) bound to a profile.
pub struct UserTokenRecord {
    pub profile_id: i64,
    pub github_login: String,
    pub github_user_id: i64,
    pub avatar_url: Option<String>,
    pub access_token: Encrypted<String>,
    pub access_token_expires_at: Option<DateTime<Utc>>,
    pub refresh_token: Option<Encrypted<String>>,
    pub refresh_token_expires_at: Option<DateTime<Utc>>,
    pub generation: i64,
    pub updated_at: DateTime<Utc>,
}

impl std::fmt::Debug for UserTokenRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserTokenRecord")
            .field("profile_id", &self.profile_id)
            .field("github_login", &self.github_login)
            .field("github_user_id", &self.github_user_id)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// Inputs to upsert a user OAuth token pair.
pub struct NewUserToken<'a> {
    pub profile_id: i64,
    pub github_login: &'a str,
    pub github_user_id: i64,
    pub avatar_url: Option<&'a str>,
    pub access_token: &'a str,
    pub access_token_expires_at: Option<DateTime<Utc>>,
    pub refresh_token: Option<&'a str>,
    pub refresh_token_expires_at: Option<DateTime<Utc>>,
    pub expected_generation: Option<i64>,
    pub now: DateTime<Utc>,
}

/// Encrypted personal GitHub token stored on Hub for projects without the Orbit GitHub App.
pub struct PersonalTokenRecord {
    pub profile_id: i64,
    pub github_login: String,
    pub github_user_id: i64,
    pub avatar_url: Option<String>,
    pub token: Encrypted<String>,
    pub updated_at: DateTime<Utc>,
}

impl std::fmt::Debug for PersonalTokenRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PersonalTokenRecord")
            .field("profile_id", &self.profile_id)
            .field("github_login", &self.github_login)
            .field("github_user_id", &self.github_user_id)
            .finish_non_exhaustive()
    }
}

/// Pending single-use OAuth PKCE state row (`github_oauth_states`).
pub struct OAuthStateRecord {
    pub profile_id: i64,
    /// The node that started the flow, which alone may finish it. `None` is one that was gone before nodes had
    /// identities.
    pub caller: Option<NodeId>,
    pub pkce_verifier: Encrypted<String>,
    /// The `redirect_uri` the flow started with.
    pub redirect_uri: String,
    pub expires_at: DateTime<Utc>,
}

impl std::fmt::Debug for OAuthStateRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthStateRecord")
            .field("profile_id", &self.profile_id)
            .field("caller", &self.caller)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// Per-device GitHub write grant (`github_node_grants`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeGrant {
    pub node: String,
    pub can_write_github: bool,
    pub updated_at: DateTime<Utc>,
}

// ---- github_app_oauth ----

pub async fn get_app_oauth() -> Result<Option<AppOAuthConfig>> {
    let Some(row) =
        sql("SELECT client_id, client_secret, updated_at FROM github_app_oauth WHERE id = 1")?
            .select_one()
            .await?
    else {
        return Ok(None);
    };
    Ok(Some(AppOAuthConfig {
        client_id: row.try_get(0)?,
        client_secret: row.try_get(1)?,
        updated_at: time(&row, 2)?,
    }))
}

pub async fn set_app_oauth(client_id: &str, client_secret: &str, now: DateTime<Utc>) -> Result<()> {
    let encrypted = encrypt(client_secret.to_owned()).await?;
    sql(
        "INSERT INTO github_app_oauth (id, client_id, client_secret, updated_at)
         VALUES (1, ?1, ?2, ?3)
         ON CONFLICT (id) DO UPDATE SET
           client_id = excluded.client_id,
           client_secret = excluded.client_secret,
           updated_at = excluded.updated_at",
    )?
    .bind(client_id)
    .bind(&encrypted)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

pub async fn delete_app_oauth() -> Result<()> {
    sql("DELETE FROM github_app_oauth WHERE id = 1")?
        .delete()
        .await?;
    Ok(())
}

// ---- github_user_tokens ----

fn user_token_row(row: &Row) -> Result<UserTokenRecord> {
    Ok(UserTokenRecord {
        profile_id: row.try_get(0)?,
        github_login: row.try_get(1)?,
        github_user_id: row.try_get(2)?,
        avatar_url: row.try_get(3)?,
        access_token: row.try_get(4)?,
        access_token_expires_at: opt_time(row, 5)?,
        refresh_token: row.try_get(6)?,
        refresh_token_expires_at: opt_time(row, 7)?,
        generation: row.try_get(8)?,
        updated_at: time(row, 9)?,
    })
}

pub async fn get_user_token(profile_id: i64) -> Result<Option<UserTokenRecord>> {
    sql(
        "SELECT profile_id, github_login, github_user_id, avatar_url, access_token,
                access_token_expires_at, refresh_token, refresh_token_expires_at,
                generation, updated_at
         FROM github_user_tokens
         WHERE profile_id = ?1",
    )?
    .bind(profile_id)
    .select_one()
    .await?
    .as_ref()
    .map(user_token_row)
    .transpose()
}

/// Inserts or updates a user OAuth token pair. When `expected_generation` is `Some(gen)`, only
/// writes if the stored row still has `generation = gen` (returning `Ok(false)` on race).
pub async fn upsert_user_token(input: &NewUserToken<'_>) -> Result<bool> {
    let enc_access = encrypt(input.access_token.to_owned()).await?;
    let enc_refresh = match input.refresh_token {
        Some(value) if !value.is_empty() => Some(encrypt(value.to_owned()).await?),
        _ => None,
    };
    let access_exp = input.access_token_expires_at.map(ts);
    let refresh_exp = input.refresh_token_expires_at.map(ts);
    let now_ts = ts(input.now);

    if let Some(expected_gen) = input.expected_generation {
        let changed = sql("UPDATE github_user_tokens
             SET github_login = ?2,
                 github_user_id = ?3,
                 avatar_url = ?4,
                 access_token = ?5,
                 access_token_expires_at = ?6,
                 refresh_token = ?7,
                 refresh_token_expires_at = ?8,
                 generation = generation + 1,
                 updated_at = ?9
             WHERE profile_id = ?1 AND generation = ?10")?
        .bind(input.profile_id)
        .bind(input.github_login)
        .bind(input.github_user_id)
        .bind(input.avatar_url)
        .bind(&enc_access)
        .bind(&access_exp)
        .bind(&enc_refresh)
        .bind(&refresh_exp)
        .bind(&now_ts)
        .bind(expected_gen)
        .update()
        .await?;
        return Ok(changed > 0);
    }

    sql("INSERT INTO github_user_tokens (
            profile_id, github_login, github_user_id, avatar_url,
            access_token, access_token_expires_at, refresh_token, refresh_token_expires_at,
            generation, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?9)
         ON CONFLICT (profile_id) DO UPDATE SET
            github_login = excluded.github_login,
            github_user_id = excluded.github_user_id,
            avatar_url = excluded.avatar_url,
            access_token = excluded.access_token,
            access_token_expires_at = excluded.access_token_expires_at,
            refresh_token = excluded.refresh_token,
            refresh_token_expires_at = excluded.refresh_token_expires_at,
            generation = github_user_tokens.generation + 1,
            updated_at = excluded.updated_at")?
    .bind(input.profile_id)
    .bind(input.github_login)
    .bind(input.github_user_id)
    .bind(input.avatar_url)
    .bind(&enc_access)
    .bind(&access_exp)
    .bind(&enc_refresh)
    .bind(&refresh_exp)
    .bind(&now_ts)
    .update()
    .await?;
    Ok(true)
}

pub async fn delete_user_token(profile_id: i64) -> Result<bool> {
    let removed = sql("DELETE FROM github_user_tokens WHERE profile_id = ?1")?
        .bind(profile_id)
        .delete()
        .await?;
    Ok(removed > 0)
}

pub async fn delete_user_token_by_github_user_id(github_user_id: i64) -> Result<u64> {
    sql("DELETE FROM github_user_tokens WHERE github_user_id = ?1")?
        .bind(github_user_id)
        .delete()
        .await
}

// ---- github_personal_tokens ----

fn personal_token_row(row: &Row) -> Result<PersonalTokenRecord> {
    Ok(PersonalTokenRecord {
        profile_id: row.try_get(0)?,
        github_login: row.try_get(1)?,
        github_user_id: row.try_get(2)?,
        avatar_url: row.try_get(3)?,
        token: row.try_get(4)?,
        updated_at: time(row, 5)?,
    })
}

pub async fn get_personal_token(profile_id: i64) -> Result<Option<PersonalTokenRecord>> {
    sql(
        "SELECT profile_id, github_login, github_user_id, avatar_url, token, updated_at
         FROM github_personal_tokens
         WHERE profile_id = ?1",
    )?
    .bind(profile_id)
    .select_one()
    .await?
    .as_ref()
    .map(personal_token_row)
    .transpose()
}

pub async fn any_personal_token() -> Result<Option<PersonalTokenRecord>> {
    sql(
        "SELECT profile_id, github_login, github_user_id, avatar_url, token, updated_at
         FROM github_personal_tokens
         ORDER BY updated_at DESC, profile_id ASC
         LIMIT 1",
    )?
    .select_one()
    .await?
    .as_ref()
    .map(personal_token_row)
    .transpose()
}

pub async fn upsert_personal_token(
    profile_id: i64,
    github_login: &str,
    github_user_id: i64,
    avatar_url: Option<&str>,
    token: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let encrypted = encrypt(token.to_owned()).await?;
    sql("INSERT INTO github_personal_tokens (
            profile_id, github_login, github_user_id, avatar_url, token, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (profile_id) DO UPDATE SET
            github_login = excluded.github_login,
            github_user_id = excluded.github_user_id,
            avatar_url = excluded.avatar_url,
            token = excluded.token,
            updated_at = excluded.updated_at")?
    .bind(profile_id)
    .bind(github_login)
    .bind(github_user_id)
    .bind(avatar_url)
    .bind(&encrypted)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

pub async fn delete_personal_token(profile_id: i64) -> Result<bool> {
    let removed = sql("DELETE FROM github_personal_tokens WHERE profile_id = ?1")?
        .bind(profile_id)
        .delete()
        .await?;
    Ok(removed > 0)
}

// ---- github_oauth_states ----

pub async fn insert_oauth_state(
    state_hash: &str,
    profile_id: i64,
    caller: NodeId,
    pkce_verifier: &str,
    redirect_uri: &str,
    expires_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<()> {
    let encrypted = encrypt(pkce_verifier.to_owned()).await?;
    crate::db::transaction(async |_| {
        sql("DELETE FROM github_oauth_states WHERE expires_at <= ?1")?
            .bind(ts(now))
            .delete()
            .await?;
        sql(
            "INSERT INTO github_oauth_states (state_hash, profile_id, caller_node, pkce_verifier, expires_at, redirect_uri)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?
        .bind(state_hash)
        .bind(profile_id)
        .bind(caller.to_string())
        .bind(&encrypted)
        .bind(ts(expires_at))
        .bind(redirect_uri)
        .update()
        .await?;
        Ok(())
    })
    .await
}

/// Atomically consumes a single-use OAuth state if it exists and has not expired.
pub async fn take_oauth_state(
    state_hash: &str,
    now: DateTime<Utc>,
) -> Result<Option<OAuthStateRecord>> {
    crate::db::transaction(async |_| {
        let row = sql(
            "SELECT profile_id, caller_node, pkce_verifier, expires_at, redirect_uri
             FROM github_oauth_states
             WHERE state_hash = ?1",
        )?
        .bind(state_hash)
        .select_one()
        .await?;
        sql("DELETE FROM github_oauth_states WHERE state_hash = ?1 OR expires_at <= ?2")?
            .bind(state_hash)
            .bind(ts(now))
            .delete()
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let expires_at = time(&row, 3)?;
        // GitHub finishes a flow only with the callback it started with, so one without a recorded callback is over.
        let Some(redirect_uri) = row.try_get(4)? else {
            return Ok(None);
        };
        if expires_at <= now {
            return Ok(None);
        }
        Ok(Some(OAuthStateRecord {
            profile_id: row.try_get(0)?,
            caller: row.try_get::<String>(1)?.parse().ok(),
            pkce_verifier: row.try_get(2)?,
            redirect_uri,
            expires_at,
        }))
    })
    .await
}

// ---- github_node_grants ----

pub async fn node_can_write_github(node: &str) -> Result<bool> {
    let granted: Option<i64> =
        sql("SELECT can_write_github FROM github_node_grants WHERE node = (SELECT id FROM nodes WHERE name = ?1)")?
            .bind(node)
            .scalar()
            .await?;
    Ok(granted == Some(1))
}

pub async fn set_node_write_github(
    node: &str,
    can_write: bool,
    now: DateTime<Utc>,
) -> Result<NodeGrant> {
    sql(
        "INSERT INTO github_node_grants (node, can_write_github, updated_at)
         VALUES ((SELECT id FROM nodes WHERE name = ?1), ?2, ?3)
         ON CONFLICT (node) DO UPDATE SET
            can_write_github = excluded.can_write_github,
            updated_at = excluded.updated_at",
    )?
    .bind(node)
    .bind(i64::from(can_write))
    .bind(ts(now))
    .update()
    .await?;
    Ok(NodeGrant {
        node: node.to_owned(),
        can_write_github: can_write,
        updated_at: now,
    })
}

pub async fn list_node_grants() -> Result<Vec<NodeGrant>> {
    let rows = sql(
        "SELECT (SELECT name FROM nodes WHERE id = node), can_write_github, updated_at
         FROM github_node_grants
         ORDER BY (SELECT name FROM nodes WHERE id = node) ASC",
    )?
    .select()
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(NodeGrant {
            node: row.try_get(0)?,
            can_write_github: row.try_get::<i64>(1)? == 1,
            updated_at: time(&row, 2)?,
        });
    }
    Ok(out)
}
