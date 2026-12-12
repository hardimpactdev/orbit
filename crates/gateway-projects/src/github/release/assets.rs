use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use reqwest::{Client, Method, Response, StatusCode, Url, header};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use zeroize::Zeroizing;

use super::{BUILDS_TAG, GitHubError, Result, Settings, token, valid_sha};

const MAX_ASSET: u64 = 256 * 1024 * 1024;
const MAX_CHECKSUM: u64 = 512;

/// A build target for a published Orbit binary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Platform {
    LinuxX86_64,
    DarwinArm64,
}

impl Platform {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LinuxX86_64 => "linux-x86_64",
            Self::DarwinArm64 => "darwin-arm64",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "linux-x86_64" => Some(Self::LinuxX86_64),
            "darwin-arm64" => Some(Self::DarwinArm64),
            _ => None,
        }
    }
}

/// A published build. Only Linux publishes a Gateway, so a Gateway has no platform.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Binary {
    Gateway,
    Agent(Platform),
}

impl Binary {
    fn asset(self, sha: &str) -> String {
        match self {
            Self::Gateway => format!("orbit-gateway-{sha}-{}", Platform::LinuxX86_64.as_str()),
            Self::Agent(platform) => format!("orbit-agent-{sha}-{}.tar.gz", platform.as_str()),
        }
    }
}

#[derive(Deserialize)]
struct Release {
    id: u64,
}

#[derive(Deserialize)]
struct Asset {
    id: u64,
    name: String,
    state: String,
    size: u64,
}

pub(super) struct Builds {
    api: String,
    repository: String,
    token: Zeroizing<String>,
    client: Client,
    assets: HashMap<String, Asset>,
}

impl Builds {
    pub(super) async fn open(settings: &Settings, api: &str, token: String) -> Result<Self> {
        let mut builds = Self {
            api: api.trim_end_matches('/').into(),
            repository: settings.repository.path(),
            token: Zeroizing::new(token),
            // Refuses redirects: `follow_download` makes the storage request itself, without the token.
            client: orbit_http::hardened_client(Duration::from_secs(5), Duration::from_secs(30))
                .timeout(Duration::from_secs(120))
                .build()
                .map_err(|_| GitHubError::Unavailable)?,
            assets: HashMap::new(),
        };
        let response = builds
            .get(
                &format!("/releases/tags/{BUILDS_TAG}"),
                "application/vnd.github+json",
            )
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(builds);
        }
        let release: Release = json(response).await?;
        for page in 1.. {
            let path = format!("/releases/{}/assets?per_page=100&page={page}", release.id);
            let assets: Vec<Asset> =
                json(builds.get(&path, "application/vnd.github+json").await?).await?;
            let more = assets.len() == 100;
            for asset in assets.into_iter().filter(|asset| asset.state == "uploaded") {
                builds.assets.insert(asset.name.clone(), asset);
            }
            if !more {
                break;
            }
        }
        Ok(builds)
    }

    async fn get(&self, path: &str, accept: &'static str) -> Result<Response> {
        self.client
            .request(
                Method::GET,
                format!(
                    "{}{}/{}",
                    self.api,
                    self.repository,
                    path.trim_start_matches('/')
                ),
            )
            .header(header::ACCEPT, accept)
            .header(header::USER_AGENT, "orbit-gateway")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .bearer_auth(self.token.as_str())
            .send()
            .await
            .map_err(|_| GitHubError::Unavailable)
    }

    fn pair(&self, binary: Binary, sha: &str) -> Option<(&Asset, &Asset)> {
        if !valid_sha(sha) {
            return None;
        }
        let name = binary.asset(sha);
        let asset = self.assets.get(&name)?;
        let checksum = self.assets.get(&format!("{name}.sha256"))?;
        (asset.size > 0
            && asset.size <= MAX_ASSET
            && checksum.size > 0
            && checksum.size <= MAX_CHECKSUM)
            .then_some((asset, checksum))
    }

    pub(super) fn contains(&self, binary: Binary, sha: &str) -> bool {
        self.pair(binary, sha).is_some()
    }

    async fn download_response(&self, asset: &Asset) -> Result<Response> {
        let response = self
            .get(
                &format!("/releases/assets/{}", asset.id),
                "application/octet-stream",
            )
            .await?;
        follow_download(&self.client, response).await
    }

    async fn checksum(&self, asset: &Asset, checksum: &Asset) -> Result<String> {
        let response = self.download_response(checksum).await?;
        let bytes = orbit_http::read_bounded_bytes(response, MAX_CHECKSUM as usize)
            .await
            .map_err(|_| GitHubError::Unavailable)?;
        parse_checksum(&bytes, &asset.name)
    }
}

async fn json<T: serde::de::DeserializeOwned>(response: Response) -> Result<T> {
    let response = response
        .error_for_status()
        .map_err(|_| GitHubError::Unavailable)?;
    orbit_http::read_bounded_json(response, super::super::BODY_LIMIT)
        .await
        .map_err(|_| GitHubError::Unavailable)
}

async fn follow_download(client: &Client, response: Response) -> Result<Response> {
    let response = if matches!(
        response.status(),
        StatusCode::FOUND | StatusCode::TEMPORARY_REDIRECT
    ) {
        storage_request(client, response.headers())
            .ok_or(GitHubError::Unavailable)?
            .send()
            .await
            .map_err(|_| GitHubError::Unavailable)?
    } else {
        response
    };
    (response.status() == StatusCode::OK)
        .then_some(response)
        .ok_or(GitHubError::Unavailable)
}

fn storage_request(
    client: &Client,
    headers: &header::HeaderMap,
) -> Option<reqwest::RequestBuilder> {
    let destination = Url::parse(headers.get(header::LOCATION)?.to_str().ok()?).ok()?;
    if destination.scheme() != "https"
        || !destination.username().is_empty()
        || destination.password().is_some()
        || destination.host_str().is_none()
    {
        return None;
    }
    // GitHub signs the storage URL. A fresh request never carries the installation token.
    Some(client.get(destination))
}

fn parse_checksum(bytes: &[u8], name: &str) -> Result<String> {
    let line = std::str::from_utf8(bytes)
        .map_err(|_| GitHubError::Unavailable)?
        .trim_end_matches(['\r', '\n']);
    let (digest, file) = line.split_once("  ").ok_or(GitHubError::Unavailable)?;
    if file != name
        || digest.len() != 64
        || !digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(GitHubError::Unavailable);
    }
    Ok(digest.into())
}

#[derive(Debug)]
pub struct Download {
    pub file: tempfile::NamedTempFile,
    pub sha256: String,
}

impl Settings {
    async fn builds(&self, api: &str) -> Result<Builds> {
        Builds::open(self, api, token(self, api, &["contents"]).await?).await
    }

    pub async fn checksum(&self, api: &str, binary: Binary, sha: &str) -> Result<Option<String>> {
        let builds = self.builds(api).await?;
        let Some((asset, checksum)) = builds.pair(binary, sha) else {
            return Ok(None);
        };
        builds.checksum(asset, checksum).await.map(Some)
    }

    /// Download into a private temporary file and verify before making the file available.
    pub async fn download(
        &self,
        api: &str,
        binary: Binary,
        sha: &str,
        directory: &Path,
    ) -> Result<Option<Download>> {
        let builds = self.builds(api).await?;
        let Some((asset, checksum)) = builds.pair(binary, sha) else {
            return Ok(None);
        };
        let sha256 = builds.checksum(asset, checksum).await?;
        let file =
            tempfile::NamedTempFile::new_in(directory).map_err(|_| GitHubError::Unavailable)?;
        let mut out =
            tokio::fs::File::from_std(file.reopen().map_err(|_| GitHubError::Unavailable)?);
        let mut response = builds.download_response(asset).await?;
        let mut digest = Sha256::new();
        let mut size = 0;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| GitHubError::Unavailable)?
        {
            size += chunk.len() as u64;
            if size > asset.size {
                return Err(GitHubError::Unavailable);
            }
            digest.update(&chunk);
            out.write_all(&chunk)
                .await
                .map_err(|_| GitHubError::Unavailable)?;
        }
        out.flush().await.map_err(|_| GitHubError::Unavailable)?;
        if size != asset.size || format!("{:x}", digest.finalize()) != sha256 {
            return Err(GitHubError::Invalid("release asset checksum"));
        }
        Ok(Some(Download { file, sha256 }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[laravel::test(app = crate::app::testing)]
    async fn release_redirect_creates_a_fresh_https_request_without_authorization(
        _app: laravel::Application,
    ) {
        #[expect(clippy::disallowed_methods, reason = "unit test request builder")]
        let client = Client::new();
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            header::HeaderValue::from_static("Bearer app-token"),
        );
        let location =
            "https://release-assets.githubusercontent.com/asset?signature=storage-signature";
        headers.insert(header::LOCATION, header::HeaderValue::from_static(location));
        let request = storage_request(&client, &headers).unwrap().build().unwrap();
        assert_eq!(request.url().as_str(), location);
        assert!(!request.headers().contains_key(header::AUTHORIZATION));

        headers.insert(
            header::LOCATION,
            header::HeaderValue::from_static("http://storage.example/asset"),
        );
        assert!(storage_request(&client, &headers).is_none());
    }

    #[test]
    fn asset_names_follow_the_binary_and_platform() {
        let sha = "a".repeat(40);
        assert_eq!(
            Binary::Gateway.asset(&sha),
            format!("orbit-gateway-{sha}-linux-x86_64")
        );
        assert_eq!(
            Binary::Agent(Platform::LinuxX86_64).asset(&sha),
            format!("orbit-agent-{sha}-linux-x86_64.tar.gz")
        );
        assert_eq!(
            Binary::Agent(Platform::DarwinArm64).asset(&sha),
            format!("orbit-agent-{sha}-darwin-arm64.tar.gz")
        );
    }

    #[test]
    fn platform_names_round_trip() {
        for platform in [Platform::LinuxX86_64, Platform::DarwinArm64] {
            assert_eq!(Platform::parse(platform.as_str()), Some(platform));
        }
        assert_eq!(Platform::parse("darwin-x86_64"), None);
    }

    #[test]
    fn checksum_must_name_the_requested_asset() {
        let name = "orbit-agent.tar.gz";
        let digest = "a".repeat(64);
        assert_eq!(
            parse_checksum(format!("{digest}  {name}\n").as_bytes(), name).unwrap(),
            digest
        );
        for wrong in [
            format!("{digest}  another.tar.gz"),
            format!("{digest}  {name}\n{digest}  {name}"),
        ] {
            assert!(parse_checksum(wrong.as_bytes(), name).is_err());
        }
    }
}
