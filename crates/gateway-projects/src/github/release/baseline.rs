//! Publishes a Hub promotion as CI's trusted release baseline (7B-3).
//!
//! The contract is `tools/ci-plan/github.py` (`PROMOTED_TAG`, `PROMOTED_VARIABLE`, `promoted_asset`,
//! `fetch_promoted`, `release_base`): the promoted candidate's exact bytes are an asset named
//! `orbit-release-manifest-<digest>.json` on the `releases-promoted` release, and the repository
//! variable `ORBIT_PROMOTED_RELEASE_SHA256` holds `<digest>`. CI only reads both.
//!
//! The asset is always uploaded first, and the variable is written only once the asset is on the
//! release, so CI never reads a digest whose bytes it cannot fetch. Each step runs with its own
//! single-permission installation token: `contents: write` for the release, and
//! `actions_variables: write` for the variable. An installation that has not approved the newer
//! Variables permission refuses only the second step ([`BaselineError::VariablePermission`]); the
//! uploaded asset stays, and the variable write succeeds on the next attempt after approval.

use std::fmt;
use std::time::Duration;

use laravel::http::client::reqwest::{Method, StatusCode, Url, header};
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::repository::repository_installation;
use super::super::{Credentials, GitHubError, request, send};
use super::manifest::sha256_hex;
use super::{BRANCH, Settings};

/// The release that holds promoted manifests (`github.PROMOTED_TAG`).
pub const PROMOTED_TAG: &str = "releases-promoted";
/// The repository variable naming the last promotion (`github.PROMOTED_VARIABLE`).
pub const PROMOTED_VARIABLE: &str = "ORBIT_PROMOTED_RELEASE_SHA256";
/// What the Hub shows while the installation lacks the Variables permission.
pub const VARIABLE_PERMISSION_MESSAGE: &str = "GitHub App needs the repository Variables (write) permission: approve the updated \
     permissions of the Orbit GitHub App installation, and the Hub publishes the promoted release baseline on its next attempt";
const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;

/// The content-addressed asset name of a promoted manifest (`github.promoted_asset`).
#[must_use]
pub fn promoted_asset(digest: &str) -> String {
    format!("orbit-release-manifest-{digest}.json")
}

/// Why a baseline step did not finish. Every variant is retryable; none undoes an earlier step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BaselineError {
    /// The bytes are not the promotion digest's, or the digest is malformed.
    Invalid(String),
    /// The asset could not be uploaded (the variable was not touched).
    Asset(String),
    /// The installation has not granted `actions_variables: write` (the asset stays uploaded).
    VariablePermission(String),
    /// The variable could not be written for another reason (the asset stays uploaded).
    Variable(String),
}

impl BaselineError {
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "release_promotion.baseline_invalid",
            Self::Asset(_) => "release_promotion.asset_unavailable",
            Self::VariablePermission(_) => "release_promotion.github_permission_required",
            Self::Variable(_) => "release_promotion.variable_unavailable",
        }
    }

    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Invalid(m) | Self::Asset(m) | Self::VariablePermission(m) | Self::Variable(m) => {
                m
            }
        }
    }
}

impl fmt::Display for BaselineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code(), self.message())
    }
}

impl std::error::Error for BaselineError {}

#[derive(Deserialize)]
struct Release {
    id: u64,
    tag_name: String,
    upload_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    id: u64,
    name: String,
    state: String,
    size: u64,
}

/// Mints an installation token with exactly `permission: write` (plus metadata) for the repository.
/// A refusal to grant it is `Ok(None)`: the installation has not approved the permission.
async fn write_token(
    api: &str,
    settings: &Settings,
    permission: &str,
) -> Result<Option<String>, GitHubError> {
    let credentials = Credentials::stored().await?;
    let installation = repository_installation(api, &credentials, &settings.repository).await?;
    let reply = send(
        request(
            Method::POST,
            api,
            &format!("/app/installations/{installation}/access_tokens"),
        )
        .token(&credentials.jwt()?)
        .json(json!({
            "repositories": [settings.repository.name],
            "permissions": { permission: "write" },
        })),
    )
    .await?;
    if matches!(
        reply.status(),
        StatusCode::FORBIDDEN | StatusCode::UNPROCESSABLE_ENTITY
    ) {
        return Ok(None);
    }
    if !reply.successful() {
        return Err(GitHubError::Unavailable);
    }
    let body: Value = reply.json().map_err(|_| GitHubError::Unavailable)?;
    let grants = body["permissions"]
        .as_object()
        .ok_or(GitHubError::Unavailable)?;
    let exact = grants.iter().all(|(name, level)| {
        (name == permission && level == "write") || (name == "metadata" && level == "read")
    }) && grants.get(permission).is_some_and(|level| level == "write");
    if !exact {
        return Ok(None);
    }
    body["token"]
        .as_str()
        .filter(|token| !token.is_empty())
        .map(|token| Some(token.to_owned()))
        .ok_or(GitHubError::Unavailable)
}

fn asset_error(what: &str) -> impl Fn(GitHubError) -> BaselineError + '_ {
    move |error| BaselineError::Asset(format!("{what}: {error}"))
}

impl Settings {
    /// Publishes the promotion `digest` with its exact `manifest` bytes: the asset, then the variable.
    pub async fn publish_promoted_baseline(
        &self,
        api: &str,
        digest: &str,
        manifest: &[u8],
    ) -> Result<(), BaselineError> {
        self.upload_promoted_manifest(api, digest, manifest).await?;
        self.write_promoted_variable(api, digest).await
    }

    /// Uploads `manifest` as `orbit-release-manifest-<digest>.json` on `releases-promoted`, creating
    /// the release when it is absent. An uploaded asset of the same name and size is kept (the name is
    /// its digest, and CI refuses bytes without it).
    pub async fn upload_promoted_manifest(
        &self,
        api: &str,
        digest: &str,
        manifest: &[u8],
    ) -> Result<(), BaselineError> {
        if sha256_hex(manifest) != digest || manifest.len() > MAX_MANIFEST_BYTES {
            return Err(BaselineError::Invalid(format!(
                "the manifest bytes do not have the promotion digest {digest}"
            )));
        }
        let token = write_token(api, self, "contents")
            .await
            .map_err(asset_error("mint a contents token"))?
            .ok_or_else(|| {
                BaselineError::Asset(
                    "the GitHub App installation did not grant contents: write".into(),
                )
            })?;
        let name = promoted_asset(digest);
        let release = self.promoted_release(api, &token).await?;
        for asset in release.assets.iter().filter(|a| a.name == name) {
            if asset.state == "uploaded" && asset.size == manifest.len() as u64 {
                return Ok(());
            }
            // An interrupted or foreign upload under the digest's name: replace it.
            let path = format!("{}/releases/assets/{}", self.repository.path(), asset.id);
            let reply = send(request(Method::DELETE, api, &path).token(&token))
                .await
                .map_err(asset_error("delete an incomplete manifest asset"))?;
            if !reply.successful() && reply.status() != StatusCode::NOT_FOUND {
                return Err(BaselineError::Asset(format!(
                    "GitHub refused deleting incomplete asset {name} ({})",
                    reply.status()
                )));
            }
        }
        let target = upload_target(api, &release.upload_url, &name)?;
        let client = orbit_http::hardened_client(Duration::from_secs(10), Duration::from_secs(30))
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|_| BaselineError::Asset("build the upload client".into()))?;
        let response = client
            .post(target)
            .header(header::ACCEPT, "application/vnd.github+json")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::USER_AGENT, "orbit-gateway")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .bearer_auth(&token)
            .body(manifest.to_vec())
            .send()
            .await
            .map_err(|_| BaselineError::Asset(format!("upload {name}")))?;
        let status = response.status();
        if status != StatusCode::CREATED {
            return Err(BaselineError::Asset(format!(
                "GitHub answered {status} to uploading {name}"
            )));
        }
        let uploaded: Asset = response
            .json()
            .await
            .map_err(|_| BaselineError::Asset(format!("read the upload answer for {name}")))?;
        if uploaded.name != name || uploaded.size != manifest.len() as u64 {
            return Err(BaselineError::Asset(format!(
                "GitHub stored {} ({} bytes), not {name} ({} bytes)",
                uploaded.name,
                uploaded.size,
                manifest.len()
            )));
        }
        Ok(())
    }

    /// The `releases-promoted` release, created as a non-latest prerelease on main when absent.
    async fn promoted_release(&self, api: &str, token: &str) -> Result<Release, BaselineError> {
        let path = format!("{}/releases/tags/{PROMOTED_TAG}", self.repository.path());
        for _ in 0..2 {
            let reply = send(request(Method::GET, api, &path).token(token))
                .await
                .map_err(asset_error("read the promoted release"))?;
            if reply.status() == StatusCode::NOT_FOUND {
                let created = send(
                    request(
                        Method::POST,
                        api,
                        &format!("{}/releases", self.repository.path()),
                    )
                    .token(token)
                    .json(json!({
                        "tag_name": PROMOTED_TAG,
                        "target_commitish": BRANCH,
                        "name": "Promoted releases",
                        "body": "Manifests of the releases this Orbit Hub promoted, by SHA-256. CI reads the one \
                                 ORBIT_PROMOTED_RELEASE_SHA256 names as its release baseline.",
                        "draft": false,
                        "prerelease": true,
                        "make_latest": "false",
                    })),
                )
                .await
                .map_err(asset_error("create the promoted release"))?;
                // 422: another writer created it first; read it again.
                if created.status() != StatusCode::CREATED
                    && created.status() != StatusCode::UNPROCESSABLE_ENTITY
                {
                    return Err(BaselineError::Asset(format!(
                        "GitHub answered {} to creating {PROMOTED_TAG}",
                        created.status()
                    )));
                }
                continue;
            }
            if !reply.successful() {
                return Err(BaselineError::Asset(format!(
                    "GitHub answered {} to reading {PROMOTED_TAG}",
                    reply.status()
                )));
            }
            let release: Release = reply
                .json()
                .map_err(|_| BaselineError::Asset(format!("read release {PROMOTED_TAG}")))?;
            if release.tag_name != PROMOTED_TAG || release.draft || release.id == 0 {
                return Err(BaselineError::Asset(format!(
                    "GitHub returned release {:?} for tag {PROMOTED_TAG}",
                    release.tag_name
                )));
            }
            return Ok(release);
        }
        Err(BaselineError::Asset(format!(
            "release {PROMOTED_TAG} is still missing after it was created"
        )))
    }

    /// Upserts `ORBIT_PROMOTED_RELEASE_SHA256` to `digest`. Call only after the asset is uploaded.
    pub async fn write_promoted_variable(
        &self,
        api: &str,
        digest: &str,
    ) -> Result<(), BaselineError> {
        if !(digest.len() == 64
            && digest
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        {
            return Err(BaselineError::Invalid(format!(
                "{digest:?} is not a promotion digest"
            )));
        }
        let variable_error = |error: GitHubError| BaselineError::Variable(error.to_string());
        let Some(token) = write_token(api, self, "actions_variables")
            .await
            .map_err(variable_error)?
        else {
            return Err(BaselineError::VariablePermission(
                VARIABLE_PERMISSION_MESSAGE.into(),
            ));
        };
        let repo = self.repository.path();
        let body = json!({ "name": PROMOTED_VARIABLE, "value": digest });
        let updated = send(
            request(
                Method::PATCH,
                api,
                &format!("{repo}/actions/variables/{PROMOTED_VARIABLE}"),
            )
            .token(&token)
            .json(body.clone()),
        )
        .await
        .map_err(variable_error)?;
        let status = match updated.status() {
            StatusCode::NOT_FOUND => send(
                request(Method::POST, api, &format!("{repo}/actions/variables"))
                    .token(&token)
                    .json(body),
            )
            .await
            .map_err(variable_error)?
            .status(),
            status => status,
        };
        match status {
            StatusCode::NO_CONTENT | StatusCode::CREATED | StatusCode::OK => Ok(()),
            StatusCode::FORBIDDEN => Err(BaselineError::VariablePermission(
                VARIABLE_PERMISSION_MESSAGE.into(),
            )),
            status => Err(BaselineError::Variable(format!(
                "GitHub answered {status} to writing {PROMOTED_VARIABLE}"
            ))),
        }
    }
}

/// The checked upload URL of the release's `upload_url` template: GitHub's upload host, or the local
/// test API's own origin.
fn upload_target(api: &str, template: &str, name: &str) -> Result<Url, BaselineError> {
    let invalid = || BaselineError::Asset(format!("refusing release upload_url {template:?}"));
    let base = template
        .split_once('{')
        .map_or(template, |(prefix, _)| prefix);
    let mut url = Url::parse(base).map_err(|_| invalid())?;
    let api = Url::parse(api).map_err(|_| invalid())?;
    let local = api.scheme() == "http" && matches!(api.host_str(), Some("127.0.0.1" | "localhost"));
    let trusted = if local {
        url.host_str() == api.host_str() && url.port() == api.port()
    } else {
        url.scheme() == "https" && url.host_str() == Some("uploads.github.com")
    };
    if !trusted || !url.username().is_empty() || url.password().is_some() {
        return Err(invalid());
    }
    url.query_pairs_mut().clear().append_pair("name", name);
    Ok(url)
}

#[cfg(test)]
#[path = "baseline_tests.rs"]
mod tests;
