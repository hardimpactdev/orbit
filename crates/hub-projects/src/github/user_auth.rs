//! Hub-owned GitHub user OAuth (PKCE `S256` on private WireGuard callback), single-flight
//! `ghu_` / `ghr_` token refresh serialized via `Locks`, and encrypted personal GitHub token
//! verification for projects without the Orbit GitHub App.
//!
//! No user token or client secret is ever logged or returned in HTTP responses.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, TimeDelta, Utc};
use laravel::http::client::{self, reqwest::Method};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::db::github_auth::{self, NewUserToken};
use crate::locks::{Key, Locks, ResourceKind};

/// Default GitHub web base URL for OAuth authorize & token exchange.
pub const DEFAULT_GITHUB_OAUTH_BASE: &str = "https://github.com";

/// Private WireGuard callback URL registered on the GitHub App: where every new flow sends the browser back to.
pub const OAUTH_CALLBACK_URL: &str = "https://hub.orbit/api/v1/github/oauth/callback";

/// The callback URL of a flow started before [`OAUTH_CALLBACK_URL`] changed. GitHub exchanges a code only with the
/// `redirect_uri` its flow started with, so such a flow finishes with this one until its 10-minute state expires.
pub const LEGACY_OAUTH_CALLBACK_URL: &str = "https://gateway.orbit/api/v1/github/oauth/callback";

/// Refresh a `ghu_` token when fewer than 2 minutes remain before expiry.
const REFRESH_MARGIN_SECS: i64 = 120;

/// Verified GitHub user identity from `GET /user`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubViewerIdentity {
    pub login: String,
    pub user_id: i64,
    pub avatar_url: Option<String>,
}

/// Token bundle returned by GitHub's `/login/oauth/access_token`.
pub struct OAuthTokenBundle {
    pub access_token: String,
    pub access_token_expires_at: Option<DateTime<Utc>>,
    pub refresh_token: Option<String>,
    pub refresh_token_expires_at: Option<DateTime<Utc>>,
}

impl std::fmt::Debug for OAuthTokenBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthTokenBundle")
            .field("access_token_expires_at", &self.access_token_expires_at)
            .field("has_refresh_token", &self.refresh_token.is_some())
            .finish_non_exhaustive()
    }
}

/// Resolved user-acting GitHub bearer token kept strictly in Hub memory.
pub struct ResolvedUserToken {
    pub token: String,
    pub login: String,
    pub source: UserTokenSource,
}

impl std::fmt::Debug for ResolvedUserToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedUserToken")
            .field("login", &self.login)
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserTokenSource {
    AppOAuth,
    PersonalToken,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserAuthError {
    NotConfigured(String),
    NotConnected(String),
    ReconnectRequired(String),
    InvalidToken(String),
    Unavailable(String),
}

impl std::fmt::Display for UserAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConfigured(msg)
            | Self::NotConnected(msg)
            | Self::ReconnectRequired(msg)
            | Self::InvalidToken(msg)
            | Self::Unavailable(msg) => f.write_str(msg),
        }
    }
}

/// Generates `len` cryptographically secure random bytes encoded as URL-safe base64 (no padding).
pub fn random_urlsafe(byte_len: usize) -> Result<String, UserAuthError> {
    let rng = SystemRandom::new();
    let mut bytes = vec![0u8; byte_len];
    rng.fill(&mut bytes)
        .map_err(|_| UserAuthError::Unavailable("system RNG unavailable".to_owned()))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// SHA-256 hex digest of an OAuth `state` parameter (only the hash is persisted in SQLite).
#[must_use]
pub fn hash_state(state: &str) -> String {
    let digest = Sha256::digest(state.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Computes the PKCE `S256` code challenge (`BASE64URL(SHA256(verifier))`).
#[must_use]
pub fn pkce_s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// Derives the GitHub OAuth base URL (uses `api` directly for localhost mock servers in tests).
#[must_use]
pub fn oauth_base_for_api(api_base: &str) -> String {
    if api_base.starts_with("http://127.0.0.1") || api_base.starts_with("http://localhost") {
        api_base.trim_end_matches('/').to_owned()
    } else {
        DEFAULT_GITHUB_OAUTH_BASE.to_owned()
    }
}

/// Builds the GitHub OAuth authorize URL for PKCE `S256`.
#[must_use]
pub fn build_authorize_url(
    oauth_base: &str,
    client_id: &str,
    state: &str,
    code_challenge: &str,
    redirect_uri: &str,
) -> String {
    let base = oauth_base.trim_end_matches('/');
    let enc = orbit_github_pr::normalize::encode_component;
    format!(
        "{base}/login/oauth/authorize?client_id={}&redirect_uri={}&state={}&code_challenge={}&code_challenge_method=S256",
        enc(client_id),
        enc(redirect_uri),
        enc(state),
        enc(code_challenge),
    )
}

/// Exchanges a GitHub OAuth authorization code + PKCE verifier for a user token bundle.
pub async fn exchange_oauth_code(
    oauth_base: &str,
    client_id: &str,
    client_secret: &str,
    code: &str,
    pkce_verifier: &str,
    redirect_uri: &str,
    now: DateTime<Utc>,
) -> Result<OAuthTokenBundle, UserAuthError> {
    let url = format!(
        "{}/login/oauth/access_token",
        oauth_base.trim_end_matches('/')
    );
    let req = client::request(Method::POST, &url)
        .header("Accept", "application/json")
        .header("User-Agent", "Orbit")
        .json(serde_json::json!({
            "client_id": client_id,
            "client_secret": client_secret,
            "code": code,
            "redirect_uri": redirect_uri,
            "code_verifier": pkce_verifier,
        }));
    let answer = super::send(req).await.map_err(|_| {
        UserAuthError::Unavailable("GitHub OAuth token exchange failed.".to_owned())
    })?;
    parse_oauth_token_response(&answer, now)
}

/// Exchanges a single-use `ghr_` refresh token for a fresh `ghu_` + `ghr_` pair.
pub async fn refresh_oauth_token(
    oauth_base: &str,
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
    now: DateTime<Utc>,
) -> Result<OAuthTokenBundle, UserAuthError> {
    let url = format!(
        "{}/login/oauth/access_token",
        oauth_base.trim_end_matches('/')
    );
    let req = client::request(Method::POST, &url)
        .header("Accept", "application/json")
        .header("User-Agent", "Orbit")
        .json(serde_json::json!({
            "client_id": client_id,
            "client_secret": client_secret,
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
        }));
    let answer = super::send(req)
        .await
        .map_err(|_| UserAuthError::Unavailable("GitHub OAuth token refresh failed.".to_owned()))?;
    parse_oauth_token_response(&answer, now)
}

fn parse_oauth_token_response(
    answer: &super::Answer,
    now: DateTime<Utc>,
) -> Result<OAuthTokenBundle, UserAuthError> {
    if !answer.successful() {
        return Err(UserAuthError::Unavailable(format!(
            "GitHub OAuth endpoint answered HTTP {}.",
            answer.status()
        )));
    }
    let body: Value = answer.json().map_err(|_| {
        UserAuthError::Unavailable("GitHub OAuth endpoint returned invalid JSON.".to_owned())
    })?;
    if let Some(err_code) = body.get("error").and_then(Value::as_str) {
        let desc = body
            .get("error_description")
            .and_then(Value::as_str)
            .unwrap_or(err_code);
        return Err(UserAuthError::ReconnectRequired(format!(
            "GitHub OAuth rejected ({err_code}): {desc}"
        )));
    }
    let access_token = body
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            UserAuthError::Unavailable("GitHub OAuth response missing access_token.".to_owned())
        })?
        .to_owned();
    let access_token_expires_at = body
        .get("expires_in")
        .and_then(Value::as_i64)
        .filter(|secs| *secs > 0)
        .map(|secs| now + TimeDelta::seconds(secs));
    let refresh_token = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let refresh_token_expires_at = body
        .get("refresh_token_expires_in")
        .and_then(Value::as_i64)
        .filter(|secs| *secs > 0)
        .map(|secs| now + TimeDelta::seconds(secs));
    Ok(OAuthTokenBundle {
        access_token,
        access_token_expires_at,
        refresh_token,
        refresh_token_expires_at,
    })
}

/// Verifies a GitHub user/personal token via `GET /user` and returns its identity.
pub async fn verify_user_token(
    api_base: &str,
    token: &str,
) -> Result<GitHubViewerIdentity, UserAuthError> {
    let req = super::request(Method::GET, api_base, "/user")
        .header("Authorization", format!("Bearer {token}"));
    let answer = super::send(req).await.map_err(|_| {
        UserAuthError::Unavailable("Could not verify GitHub user identity.".to_owned())
    })?;
    if answer.status() == 401 || answer.status() == 403 {
        return Err(UserAuthError::InvalidToken(
            "GitHub rejected the provided credentials.".to_owned(),
        ));
    }
    if !answer.successful() {
        return Err(UserAuthError::Unavailable(format!(
            "GitHub /user returned HTTP {}.",
            answer.status()
        )));
    }
    let body: Value = answer.json().map_err(|_| {
        UserAuthError::Unavailable("GitHub /user returned invalid JSON.".to_owned())
    })?;
    let login = body
        .get("login")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            UserAuthError::Unavailable("GitHub /user response missing login.".to_owned())
        })?
        .to_owned();
    let user_id = body
        .get("id")
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
        .ok_or_else(|| {
            UserAuthError::Unavailable("GitHub /user response missing id.".to_owned())
        })?;
    let avatar_url = body
        .get("avatar_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok(GitHubViewerIdentity {
        login,
        user_id,
        avatar_url,
    })
}

/// Resolves an active user-acting GitHub token for `profile_id`.
///
/// - When `prefer_personal` is `true` (e.g. a project with `pr_actor = 'personal'`), prefers the
///   encrypted personal GitHub token on Hub.
/// - Otherwise uses the connected GitHub App user-to-server OAuth token (`ghu_`), refreshing it
///   under a per-profile `Locks` claim if near expiry; falls back to the encrypted personal token
///   when no OAuth token is stored.
pub async fn resolve_user_token(
    locks: &Locks,
    api_base: &str,
    profile_id: i64,
    prefer_personal: bool,
    now: DateTime<Utc>,
) -> Result<ResolvedUserToken, UserAuthError> {
    if prefer_personal {
        let record = github_auth::get_personal_token(profile_id)
            .await
            .map_err(|err| UserAuthError::Unavailable(err.to_string()))?;
        let record = match record {
            Some(r) => Some(r),
            None => github_auth::any_personal_token()
                .await
                .map_err(|err| UserAuthError::Unavailable(err.to_string()))?,
        };
        if let Some(personal) = record {
            return Ok(ResolvedUserToken {
                token: personal.token.into_inner(),
                login: personal.github_login,
                source: UserTokenSource::PersonalToken,
            });
        }
        return Err(UserAuthError::NotConnected(
            "This project uses personal GitHub auth, but no personal GitHub token is saved on Hub."
                .to_owned(),
        ));
    }

    let user_record = github_auth::get_user_token(profile_id)
        .await
        .map_err(|err| UserAuthError::Unavailable(err.to_string()))?;
    let Some(record) = user_record else {
        if let Some(personal) = github_auth::get_personal_token(profile_id)
            .await
            .map_err(|err| UserAuthError::Unavailable(err.to_string()))?
        {
            return Ok(ResolvedUserToken {
                token: personal.token.into_inner(),
                login: personal.github_login,
                source: UserTokenSource::PersonalToken,
            });
        }
        return Err(UserAuthError::NotConnected(
            "Connect your GitHub account in Conn Settings to act on pull requests.".to_owned(),
        ));
    };

    let needs_refresh = record
        .access_token_expires_at
        .is_some_and(|exp| exp <= now + TimeDelta::seconds(REFRESH_MARGIN_SECS));
    if !needs_refresh {
        return Ok(ResolvedUserToken {
            token: record.access_token.into_inner(),
            login: record.github_login,
            source: UserTokenSource::AppOAuth,
        });
    }

    // Serialize refresh per profile so single-use refresh tokens never race.
    let _claim = locks
        .claim(
            [Key::new(
                ResourceKind::GitHubUserRefresh,
                profile_id.to_string(),
            )],
            None,
        )
        .await
        .map_err(|_| {
            UserAuthError::Unavailable("Could not acquire OAuth refresh lock.".to_owned())
        })?;

    let latest = github_auth::get_user_token(profile_id)
        .await
        .map_err(|err| UserAuthError::Unavailable(err.to_string()))?
        .ok_or_else(|| {
            UserAuthError::ReconnectRequired(
                "GitHub connection was revoked; reconnect in Settings.".to_owned(),
            )
        })?;
    let still_needs_refresh = latest
        .access_token_expires_at
        .is_some_and(|exp| exp <= now + TimeDelta::seconds(REFRESH_MARGIN_SECS));
    if !still_needs_refresh {
        return Ok(ResolvedUserToken {
            token: latest.access_token.into_inner(),
            login: latest.github_login,
            source: UserTokenSource::AppOAuth,
        });
    }

    let Some(refresh_tok) = latest.refresh_token else {
        return Err(UserAuthError::ReconnectRequired(
            "GitHub OAuth token expired with no refresh token; reconnect in Settings.".to_owned(),
        ));
    };
    if latest
        .refresh_token_expires_at
        .is_some_and(|exp| exp <= now)
    {
        return Err(UserAuthError::ReconnectRequired(
            "GitHub OAuth refresh token expired; reconnect in Settings.".to_owned(),
        ));
    }
    let oauth_cfg = github_auth::get_app_oauth()
        .await
        .map_err(|err| UserAuthError::Unavailable(err.to_string()))?
        .ok_or_else(|| {
            UserAuthError::NotConfigured(
                "GitHub App OAuth client credentials are not configured on Hub.".to_owned(),
            )
        })?;
    let oauth_base = oauth_base_for_api(api_base);
    let refreshed = refresh_oauth_token(
        &oauth_base,
        &oauth_cfg.client_id,
        oauth_cfg.client_secret.as_str(),
        refresh_tok.as_str(),
        now,
    )
    .await?;
    let _ = github_auth::upsert_user_token(&NewUserToken {
        profile_id,
        github_login: &latest.github_login,
        github_user_id: latest.github_user_id,
        avatar_url: latest.avatar_url.as_deref(),
        access_token: &refreshed.access_token,
        access_token_expires_at: refreshed.access_token_expires_at,
        refresh_token: refreshed.refresh_token.as_deref(),
        refresh_token_expires_at: refreshed.refresh_token_expires_at,
        expected_generation: Some(latest.generation),
        now,
    })
    .await
    .map_err(|err| UserAuthError::Unavailable(err.to_string()))?;

    Ok(ResolvedUserToken {
        token: refreshed.access_token,
        login: latest.github_login,
        source: UserTokenSource::AppOAuth,
    })
}
