//! Restricted Hub-only GitHub App authentication for Organization Scale Sets.
//!
//! Reuses [`crate::github::Credentials`] (`stored`/`jwt`) and verifies the organization
//! installation directly against GitHub, minting:
//! - an organization token restricted SOLELY to `organization_self_hosted_runners: write`,
//! - a single-repository read token restricted SOLELY to `actions: read` for job correlation,
//! - an org runner registration token (`POST /orgs/{org}/actions/runners/registration-token`), and
//! - the Actions Service admin connection (`POST /actions/runner-registration` with
//!   `Authorization: RemoteAuth <registration_token>` and `{"url": "<web-org-url>", "runner_event": "register"}`),
//!   matching official `actions/scaleset` v0.5.0 (`client.go:883-1059`).
//!
//! No token, JWT, or private key ever leaves Hub memory or appears in any public endpoint.

use std::collections::BTreeMap;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use laravel::http::client::reqwest::Method;
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::client::{USER_AGENT, send_bounded_secret, trim_bom};
use super::{RedactedSecret, ScaleSetError, validate_actions_url};
use crate::github::{Credentials, GitHubError, ok_json, request, send};

/// Bounded clock-skew tolerance (5 minutes) applied to GitHub token expiry checks so small Hub
/// clock lag behind GitHub's server clock does not reject valid 1-hour tokens while still failing
/// closed on expired or excessively long-lived tokens.
pub const CLOCK_SKEW_TOLERANCE_SECS: i64 = 300;

/// Maximum nominal lifetime (seconds) for GitHub installation access tokens and runner
/// registration tokens (1 hour) before adding [`CLOCK_SKEW_TOLERANCE_SECS`].
const MAX_GITHUB_TOKEN_LIFETIME_SECS: i64 = 3600;

/// Maximum bounded lifetime (seconds) accepted for an Actions Service admin JWT `exp` claim.
const MAX_ADMIN_JWT_LIFETIME_SECS: i64 = 24 * 3600;

/// Maximum retries on `401`/`403` during `POST /actions/runner-registration` to absorb brief
/// propagation lag of a freshly minted registration token (`actions/scaleset` v0.5.0
/// `client.go:1014-1018`).
const REGISTRATION_EXCHANGE_RETRIES: usize = 2;
const REGISTRATION_RETRY_BACKOFF: [Duration; 2] =
    [Duration::from_millis(50), Duration::from_millis(100)];

/// Verified organization installation summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgInstallation {
    pub id: i64,
    pub organization: String,
}

/// Authenticated Actions Service registration endpoint and admin bearer token.
#[derive(Debug, Clone)]
pub struct ActionsAdminAuth {
    pub actions_url: Url,
    pub token: RedactedSecret,
}

/// Verifies the stored GitHub App's installation on `organization` matches
/// `expected_installation_id`, is active (not suspended), belongs to an Organization account, and
/// holds `organization_self_hosted_runners: write`.
pub async fn verify_org_installation(
    api: &str,
    credentials: &Credentials,
    organization: &str,
    expected_installation_id: i64,
) -> Result<OrgInstallation, ScaleSetError> {
    let jwt = Zeroizing::new(credentials.jwt().map_err(map_cred_err)?);
    let path = format!("/orgs/{organization}/installation");
    let response = send(request(Method::GET, api, &path).token(jwt.as_str()))
        .await
        .map_err(|_| {
            ScaleSetError::UpstreamUnavailable("could not reach GitHub org installation API".into())
        })?;
    if response.status().as_u16() == 404 {
        return Err(ScaleSetError::NotAuthorized(format!(
            "GitHub App is not installed on organization {organization}"
        )));
    }
    let data = ok_json(&response).map_err(|_| {
        ScaleSetError::UpstreamUnavailable("GitHub refused org installation read".into())
    })?;

    let id = data["id"].as_i64().unwrap_or(0);
    if id <= 0 || id != expected_installation_id {
        return Err(ScaleSetError::NotAuthorized(format!(
            "organization installation ID {id} does not match approved installation {expected_installation_id}"
        )));
    }
    if data["app_id"].as_i64() != Some(credentials.app_id) {
        return Err(ScaleSetError::NotAuthorized(
            "organization installation belongs to another GitHub App".into(),
        ));
    }
    let account_login = data["account"]["login"].as_str().unwrap_or_default();
    let account_type = data["account"]["type"].as_str().unwrap_or_default();
    if !account_login.eq_ignore_ascii_case(organization) || account_type != "Organization" {
        return Err(ScaleSetError::NotAuthorized(
            "installation account does not match approved organization".into(),
        ));
    }
    if !data["suspended_at"].is_null() {
        return Err(ScaleSetError::NotAuthorized(
            "GitHub App organization installation is suspended".into(),
        ));
    }
    if data["permissions"]["organization_self_hosted_runners"].as_str() != Some("write") {
        return Err(ScaleSetError::NotAuthorized(
            "GitHub App installation lacks organization_self_hosted_runners: write".into(),
        ));
    }

    Ok(OrgInstallation {
        id,
        organization: account_login.to_owned(),
    })
}

/// Mints an organization installation token restricted SOLELY to
/// `organization_self_hosted_runners: write` (fails closed if GitHub returns any broader grant).
pub async fn mint_org_runner_token(
    api: &str,
    credentials: &Credentials,
    installation_id: i64,
) -> Result<RedactedSecret, ScaleSetError> {
    let wanted = BTreeMap::from([(
        "organization_self_hosted_runners".to_owned(),
        "write".to_owned(),
    )]);
    mint_restricted(api, credentials, installation_id, None, &wanted).await
}

/// Mints a repository-scoped read token restricted SOLELY to `actions: read` on `repository_name`
/// for verifying workflow runs, attempts, and jobs against the GitHub REST API.
pub async fn mint_repo_actions_read_token(
    api: &str,
    credentials: &Credentials,
    installation_id: i64,
    repository_name: &str,
) -> Result<RedactedSecret, ScaleSetError> {
    let wanted = BTreeMap::from([("actions".to_owned(), "read".to_owned())]);
    mint_restricted(
        api,
        credentials,
        installation_id,
        Some(repository_name),
        &wanted,
    )
    .await
}

async fn mint_restricted(
    api: &str,
    credentials: &Credentials,
    installation_id: i64,
    repository_name: Option<&str>,
    wanted: &BTreeMap<String, String>,
) -> Result<RedactedSecret, ScaleSetError> {
    let jwt = Zeroizing::new(credentials.jwt().map_err(map_cred_err)?);
    let body = match repository_name {
        Some(repo) => json!({"repositories": [repo], "permissions": wanted}),
        None => json!({"permissions": wanted}),
    };
    let path = format!("/app/installations/{installation_id}/access_tokens");
    let (status, raw_body) = send_bounded_secret(
        request(Method::POST, api, &path)
            .token(jwt.as_str())
            .json(body),
        "mint restricted GitHub token",
    )
    .await?;
    if matches!(status, 401 | 403 | 404 | 422) {
        return Err(ScaleSetError::NotAuthorized(
            "GitHub refused restricted installation token mint".into(),
        ));
    }
    if !(200..300).contains(&status) {
        return Err(ScaleSetError::UpstreamUnavailable(
            "could not mint restricted GitHub token".into(),
        ));
    }
    let mut reply: Value = serde_json::from_slice(trim_bom(&raw_body)).map_err(|_| {
        ScaleSetError::UpstreamUnavailable("invalid GitHub access_tokens answer".into())
    })?;
    let token = checked_restricted_mint(&reply, wanted, Utc::now());
    orbit_proto::seal::zeroize_value(&mut reply);
    let token = token.ok_or_else(|| {
        ScaleSetError::NotAuthorized(
            "minted installation token exceeded requested permission scope or expiry bounds".into(),
        )
    })?;
    Ok(RedactedSecret::new(token))
}

/// Validates a minted installation token carries ONLY `wanted` permissions (plus optional
/// `metadata: read`) and expires within `1..=(3600 + CLOCK_SKEW_TOLERANCE_SECS)` seconds.
pub(crate) fn checked_restricted_mint(
    reply: &Value,
    wanted: &BTreeMap<String, String>,
    now: DateTime<Utc>,
) -> Option<String> {
    let expires = DateTime::parse_from_rfc3339(reply["expires_at"].as_str()?)
        .ok()?
        .with_timezone(&Utc);
    let remaining = (expires - now).num_seconds();
    if !(1..=(MAX_GITHUB_TOKEN_LIFETIME_SECS + CLOCK_SKEW_TOLERANCE_SECS)).contains(&remaining) {
        return None;
    }
    let grants = reply["permissions"].as_object()?;
    let has_all_wanted = wanted
        .iter()
        .all(|(k, v)| grants.get(k).and_then(Value::as_str) == Some(v.as_str()));
    let no_extra = grants
        .iter()
        .all(|(k, v)| wanted.contains_key(k) || (k == "metadata" && v.as_str() == Some("read")));
    if !(has_all_wanted && no_extra) {
        return None;
    }
    let token = reply["token"]
        .as_str()
        .filter(|t| !t.is_empty() && t.len() <= 4096)?;
    Some(token.to_owned())
}

#[derive(Deserialize)]
struct RegistrationTokenReply {
    token: String,
    #[serde(default)]
    expires_at: Option<String>,
}

#[derive(Deserialize)]
struct RunnerRegistrationReply {
    url: String,
    token: String,
    #[serde(default)]
    token_schema: Option<String>,
}

#[derive(Deserialize)]
struct JwtExpClaims {
    exp: i64,
}

/// Computes the web organization config URL expected in the `POST /actions/runner-registration`
/// request body (`actions/scaleset` v0.5.0 `client.go:980-986`, `config.go:75-97`).
///
/// - For hosted GitHub (`https://api.github.com`), returns `https://github.com/{organization}`.
/// - For hosted `*.ghe.com` API hosts (`https://api.<tenant>.ghe.com`), strips `api.`.
/// - For GHES (`https://<host>/api/v3`), strips `/api/v3`.
/// - For local/custom synthetic APIs (`http://127.0.0.1:<port>`), returns `{origin}/{organization}`.
pub(crate) fn github_org_config_url(
    api: &str,
    organization: &str,
) -> Result<String, ScaleSetError> {
    let mut parsed = Url::parse(api).map_err(|_| {
        ScaleSetError::UpstreamUnavailable("invalid configured GitHub API URL".into())
    })?;
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    if host == "api.github.com" {
        parsed
            .set_host(Some("github.com"))
            .map_err(|_| ScaleSetError::UpstreamUnavailable("invalid GitHub host".into()))?;
        parsed.set_path(&format!("/{organization}"));
    } else if let Some(rest) = host.strip_prefix("api.")
        && rest.ends_with(".ghe.com")
    {
        parsed
            .set_host(Some(rest))
            .map_err(|_| ScaleSetError::UpstreamUnavailable("invalid GitHub host".into()))?;
        parsed.set_path(&format!("/{organization}"));
    } else {
        let base_path = parsed.path().trim_end_matches('/');
        let stripped = base_path.strip_suffix("/api/v3").unwrap_or(base_path);
        parsed.set_path(&format!("{stripped}/{organization}"));
    }
    parsed.set_query(None);
    parsed.set_fragment(None);
    Ok(parsed.to_string())
}

/// Validates a runner registration token response (`POST /orgs/{org}/actions/runners/registration-token`).
pub(crate) fn checked_registration_token(
    token: &str,
    expires_at: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(), ScaleSetError> {
    if token.is_empty() || token.len() > 4096 {
        return Err(ScaleSetError::UpstreamUnavailable(
            "GitHub runner registration-token response returned an invalid token".into(),
        ));
    }
    if let Some(raw_exp) = expires_at {
        let expires = DateTime::parse_from_rfc3339(raw_exp)
            .map_err(|_| {
                ScaleSetError::UpstreamUnavailable(
                    "GitHub runner registration-token response had invalid expires_at".into(),
                )
            })?
            .with_timezone(&Utc);
        let remaining = (expires - now).num_seconds();
        if !(1..=(MAX_GITHUB_TOKEN_LIFETIME_SECS + CLOCK_SKEW_TOLERANCE_SECS)).contains(&remaining)
        {
            return Err(ScaleSetError::NotAuthorized(
                "GitHub runner registration-token expiry was outside allowed bounds".into(),
            ));
        }
    }
    Ok(())
}

/// Validates an Actions Service admin JWT's `exp` claim (unverified decode, matching
/// `actions/scaleset` v0.5.0 `client.go:1067-1081`) with bounded clock-skew tolerance.
pub(crate) fn checked_admin_jwt_expiry(
    token: &str,
    now: DateTime<Utc>,
) -> Result<(), ScaleSetError> {
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(sig), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(ScaleSetError::UpstreamUnavailable(
            "Actions runner-registration returned a non-JWT admin token".into(),
        ));
    };
    if header.is_empty() || payload.is_empty() || sig.is_empty() {
        return Err(ScaleSetError::UpstreamUnavailable(
            "Actions runner-registration returned a malformed JWT admin token".into(),
        ));
    }
    let decoded = Zeroizing::new(URL_SAFE_NO_PAD.decode(payload).map_err(|_| {
        ScaleSetError::UpstreamUnavailable(
            "Actions admin JWT payload is not valid base64url".into(),
        )
    })?);
    let claims: JwtExpClaims = serde_json::from_slice(&decoded).map_err(|_| {
        ScaleSetError::UpstreamUnavailable("Actions admin JWT payload missing exp claim".into())
    })?;
    let now_ts = now.timestamp();
    if claims.exp <= now_ts - CLOCK_SKEW_TOLERANCE_SECS
        || claims.exp > now_ts + MAX_ADMIN_JWT_LIFETIME_SECS
    {
        return Err(ScaleSetError::NotAuthorized(
            "Actions admin JWT expiry is outside allowed bounds".into(),
        ));
    }
    Ok(())
}

/// Two-step Actions Service admin token exchange matching official `actions/scaleset` v0.5.0
/// (`client.go:883-1059`):
/// 1. `POST /orgs/{org}/actions/runners/registration-token` (`Authorization: Bearer <org_token>`,
///    expecting `201 Created`).
/// 2. `POST /actions/runner-registration` (`Authorization: RemoteAuth <registration_token>`, JSON
///    body `{"url": "<web-org-url>", "runner_event": "register"}`, expecting `2xx`).
pub async fn exchange_actions_admin_token(
    api: &str,
    organization: &str,
    org_runner_token: &RedactedSecret,
) -> Result<ActionsAdminAuth, ScaleSetError> {
    let registration_token =
        get_runner_registration_token(api, organization, org_runner_token).await?;
    exchange_registration_token_for_admin_auth(api, organization, &registration_token).await
}

async fn get_runner_registration_token(
    api: &str,
    organization: &str,
    org_runner_token: &RedactedSecret,
) -> Result<RedactedSecret, ScaleSetError> {
    let path = format!("/orgs/{organization}/actions/runners/registration-token");
    let (status, raw_body) = send_bounded_secret(
        request(Method::POST, api, &path)
            .header("Content-Type", "application/vnd.github.v3+json")
            .user_agent(USER_AGENT)
            .token(org_runner_token.expose()),
        "mint org runner registration token",
    )
    .await?;
    if matches!(status, 401 | 403 | 404) {
        return Err(ScaleSetError::NotAuthorized(
            "GitHub refused org runner registration-token request".into(),
        ));
    }
    if status != 201 {
        return Err(ScaleSetError::UpstreamUnavailable(format!(
            "GitHub runner registration-token request failed (HTTP {status})"
        )));
    }
    let reply: RegistrationTokenReply =
        serde_json::from_slice(trim_bom(&raw_body)).map_err(|_| {
            ScaleSetError::UpstreamUnavailable("malformed runner registration-token reply".into())
        })?;
    checked_registration_token(&reply.token, reply.expires_at.as_deref(), Utc::now())?;
    Ok(RedactedSecret::new(reply.token))
}

async fn exchange_registration_token_for_admin_auth(
    api: &str,
    organization: &str,
    registration_token: &RedactedSecret,
) -> Result<ActionsAdminAuth, ScaleSetError> {
    let config_url = github_org_config_url(api, organization)?;
    let body = json!({
        "url": config_url,
        "runner_event": "register",
    });

    let mut attempt = 0;
    let (status, raw_body) = loop {
        let auth_header = Zeroizing::new(format!("RemoteAuth {}", registration_token.expose()));
        let (status, raw_body) = send_bounded_secret(
            request(Method::POST, api, "/actions/runner-registration")
                .header("Authorization", auth_header.as_str())
                .header("Content-Type", "application/json")
                .user_agent(USER_AGENT)
                .json(body.clone()),
            "exchange Actions admin connection",
        )
        .await?;
        drop(auth_header);
        if matches!(status, 401 | 403) && attempt < REGISTRATION_EXCHANGE_RETRIES {
            tokio::time::sleep(REGISTRATION_RETRY_BACKOFF[attempt]).await;
            attempt += 1;
            continue;
        }
        break (status, raw_body);
    };

    if matches!(status, 401 | 403 | 404) {
        return Err(ScaleSetError::NotAuthorized(
            "GitHub refused Actions runner-registration token exchange".into(),
        ));
    }
    if !(200..300).contains(&status) {
        return Err(ScaleSetError::UpstreamUnavailable(format!(
            "Actions runner-registration failed (HTTP {status})"
        )));
    }
    let reply: RunnerRegistrationReply =
        serde_json::from_slice(trim_bom(&raw_body)).map_err(|_| {
            ScaleSetError::UpstreamUnavailable("malformed Actions runner-registration reply".into())
        })?;
    if reply.token.is_empty() || reply.token.len() > 16_384 {
        return Err(ScaleSetError::UpstreamUnavailable(
            "Actions runner-registration returned an invalid token".into(),
        ));
    }
    if let Some(schema) = &reply.token_schema
        && !schema.eq_ignore_ascii_case("OAuthAccessToken")
    {
        return Err(ScaleSetError::UpstreamUnavailable(
            "unexpected Actions token_schema".into(),
        ));
    }
    checked_admin_jwt_expiry(&reply.token, Utc::now())?;
    let actions_url = validate_actions_url(api, &reply.url)?;
    Ok(ActionsAdminAuth {
        actions_url,
        token: RedactedSecret::new(reply.token),
    })
}

fn map_cred_err(err: GitHubError) -> ScaleSetError {
    match err {
        GitHubError::Missing | GitHubError::Key => ScaleSetError::AppMissing,
        GitHubError::NotInstalled => {
            ScaleSetError::NotAuthorized("GitHub App is not installed".into())
        }
        GitHubError::Invalid(what) => {
            ScaleSetError::UpstreamUnavailable(format!("invalid GitHub input: {what}"))
        }
        GitHubError::Unavailable => {
            ScaleSetError::UpstreamUnavailable("GitHub credentials unavailable".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_jwt_with_exp(exp: i64) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(json!({"exp": exp, "iss": "actions"}).to_string());
        format!("{header}.{payload}.signature_part")
    }

    #[test]
    fn restricted_mint_allows_small_clock_skew_and_rejects_broader_or_bad_expiry() {
        let now = Utc::now();
        let valid_exp = (now + chrono::TimeDelta::minutes(55)).to_rfc3339();
        let skewed_exp = (now + chrono::TimeDelta::seconds(3600 + 120)).to_rfc3339();
        let wanted = BTreeMap::from([(
            "organization_self_hosted_runners".to_owned(),
            "write".to_owned(),
        )]);

        let ok = json!({
            "token": "ghs_org_runner_only",
            "expires_at": valid_exp,
            "permissions": {"organization_self_hosted_runners": "write"}
        });
        assert_eq!(
            checked_restricted_mint(&ok, &wanted, now).as_deref(),
            Some("ghs_org_runner_only")
        );

        // Hub clock 2 minutes behind GitHub clock -> expires_at is 3720s ahead -> still accepted!
        let ok_skew = json!({
            "token": "ghs_org_runner_skew",
            "expires_at": skewed_exp,
            "permissions": {"organization_self_hosted_runners": "write"}
        });
        assert_eq!(
            checked_restricted_mint(&ok_skew, &wanted, now).as_deref(),
            Some("ghs_org_runner_skew")
        );

        let ok_with_metadata = json!({
            "token": "ghs_org_runner_only",
            "expires_at": valid_exp,
            "permissions": {"organization_self_hosted_runners": "write", "metadata": "read"}
        });
        assert!(checked_restricted_mint(&ok_with_metadata, &wanted, now).is_some());

        // Broader grant (contents, administration, workflows), wrong level, expired, or excessive expiry -> refused!
        for bad in [
            json!({
                "token": "ghs_broad",
                "expires_at": valid_exp,
                "permissions": {"organization_self_hosted_runners": "write", "contents": "read"}
            }),
            json!({
                "token": "ghs_broad",
                "expires_at": valid_exp,
                "permissions": {"organization_self_hosted_runners": "write", "administration": "write"}
            }),
            json!({
                "token": "ghs_ro",
                "expires_at": valid_exp,
                "permissions": {"organization_self_hosted_runners": "read"}
            }),
            json!({
                "token": "ghs_expired",
                "expires_at": (now - chrono::TimeDelta::minutes(1)).to_rfc3339(),
                "permissions": {"organization_self_hosted_runners": "write"}
            }),
            json!({
                "token": "ghs_too_long",
                "expires_at": (now + chrono::TimeDelta::hours(2)).to_rfc3339(),
                "permissions": {"organization_self_hosted_runners": "write"}
            }),
        ] {
            assert!(
                checked_restricted_mint(&bad, &wanted, now).is_none(),
                "{bad}"
            );
        }
    }

    #[test]
    fn org_config_url_matches_official_scaleset_host_mapping() {
        assert_eq!(
            github_org_config_url("https://api.github.com", "hardimpactdev").unwrap(),
            "https://github.com/hardimpactdev"
        );
        assert_eq!(
            github_org_config_url("https://api.acme.ghe.com", "hardimpactdev").unwrap(),
            "https://acme.ghe.com/hardimpactdev"
        );
        assert_eq!(
            github_org_config_url("https://ghes.example.com/api/v3", "hardimpactdev").unwrap(),
            "https://ghes.example.com/hardimpactdev"
        );
        assert_eq!(
            github_org_config_url("http://127.0.0.1:41234", "hardimpactdev").unwrap(),
            "http://127.0.0.1:41234/hardimpactdev"
        );
    }

    #[test]
    fn admin_jwt_expiry_tolerates_small_clock_skew_and_rejects_expired_or_malformed() {
        let now = Utc::now();
        assert!(checked_admin_jwt_expiry(&test_jwt_with_exp(now.timestamp() + 600), now).is_ok());
        // Hub clock 2 minutes ahead of Actions Service -> exp appears 120s in the past -> tolerated within 5m skew.
        assert!(checked_admin_jwt_expiry(&test_jwt_with_exp(now.timestamp() - 120), now).is_ok());
        // Expired well past skew tolerance -> refused.
        assert!(checked_admin_jwt_expiry(&test_jwt_with_exp(now.timestamp() - 600), now).is_err());
        // Non-JWT -> refused.
        assert!(checked_admin_jwt_expiry("not-a-jwt", now).is_err());
    }
}
