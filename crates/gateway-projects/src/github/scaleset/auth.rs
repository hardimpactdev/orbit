//! Restricted Hub-only GitHub App authentication for Organization Scale Sets.
//!
//! Reuses [`crate::github::Credentials`] (`stored`/`jwt`) and verifies the organization
//! installation directly against GitHub, minting:
//! - an organization token restricted SOLELY to `organization_self_hosted_runners: write`,
//! - a single-repository read token restricted SOLELY to `actions: read` for job correlation, and
//! - the Actions Service admin registration token (`POST /orgs/{org}/actions/runner-registration`).
//!
//! No token, JWT, or private key ever leaves Hub memory or appears in any public endpoint.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use laravel::http::client::reqwest::Method;
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{RedactedSecret, ScaleSetError, validate_actions_url};
use crate::github::{Credentials, GitHubError, ok_json, request, send};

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
    let jwt = credentials.jwt().map_err(map_cred_err)?;
    let path = format!("/orgs/{organization}/installation");
    let response = send(request(Method::GET, api, &path).token(&jwt))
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
    let jwt = credentials.jwt().map_err(map_cred_err)?;
    let body = match repository_name {
        Some(repo) => json!({"repositories": [repo], "permissions": wanted}),
        None => json!({"permissions": wanted}),
    };
    let path = format!("/app/installations/{installation_id}/access_tokens");
    let response = send(request(Method::POST, api, &path).token(&jwt).json(body))
        .await
        .map_err(|_| {
            ScaleSetError::UpstreamUnavailable("could not mint restricted GitHub token".into())
        })?;
    if matches!(response.status().as_u16(), 403 | 404 | 422) {
        return Err(ScaleSetError::NotAuthorized(
            "GitHub refused restricted installation token mint".into(),
        ));
    }
    let reply = ok_json(&response).map_err(|_| {
        ScaleSetError::UpstreamUnavailable("invalid GitHub access_tokens answer".into())
    })?;
    let token = checked_restricted_mint(&reply, wanted, Utc::now()).ok_or_else(|| {
        ScaleSetError::NotAuthorized(
            "minted installation token exceeded requested permission scope or expiry bounds".into(),
        )
    })?;
    Ok(RedactedSecret::new(token))
}

/// Validates a minted installation token carries ONLY `wanted` permissions (plus optional
/// `metadata: read`) and expires within `1..=3600` seconds.
pub(crate) fn checked_restricted_mint(
    reply: &Value,
    wanted: &BTreeMap<String, String>,
    now: DateTime<Utc>,
) -> Option<String> {
    let expires = DateTime::parse_from_rfc3339(reply["expires_at"].as_str()?)
        .ok()?
        .with_timezone(&Utc);
    if !(1..=3600).contains(&(expires - now).num_seconds()) {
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
struct RunnerRegistrationReply {
    url: String,
    token: String,
    #[serde(default)]
    token_schema: Option<String>,
}

/// Exchanges the restricted org runner token for the GitHub Actions Service admin token
/// (`POST /orgs/{org}/actions/runner-registration`), matching official `actions/scaleset` v0.5.0.
pub async fn exchange_actions_admin_token(
    api: &str,
    organization: &str,
    org_runner_token: &RedactedSecret,
) -> Result<ActionsAdminAuth, ScaleSetError> {
    let path = format!("/orgs/{organization}/actions/runner-registration");
    let response = send(request(Method::POST, api, &path).token(org_runner_token.expose()))
        .await
        .map_err(|_| {
            ScaleSetError::UpstreamUnavailable(
                "could not reach Actions runner-registration API".into(),
            )
        })?;
    if matches!(response.status().as_u16(), 401 | 403 | 404) {
        return Err(ScaleSetError::NotAuthorized(
            "GitHub refused Actions runner-registration token exchange".into(),
        ));
    }
    if !response.successful() {
        return Err(ScaleSetError::UpstreamUnavailable(
            "Actions runner-registration failed".into(),
        ));
    }
    let reply: RunnerRegistrationReply = response.json().map_err(|_| {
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

    #[test]
    fn restricted_mint_rejects_broader_permissions_and_bad_expiry() {
        let now = Utc::now();
        let valid_exp = (now + chrono::TimeDelta::minutes(55)).to_rfc3339();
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

        let ok_with_metadata = json!({
            "token": "ghs_org_runner_only",
            "expires_at": valid_exp,
            "permissions": {"organization_self_hosted_runners": "write", "metadata": "read"}
        });
        assert!(checked_restricted_mint(&ok_with_metadata, &wanted, now).is_some());

        // Broader grant (contents, administration, workflows), wrong level, or expired -> refused!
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
}
