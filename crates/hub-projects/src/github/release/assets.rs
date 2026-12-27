use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::path::Path;
use std::time::Duration;

use orbit_github_api::{CachePolicy, GitHubApi, Priority, RequestSpec};
use reqwest::{Client, Method, Response, StatusCode, Url, header};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use zeroize::Zeroizing;

use super::super::{PAGE_SIZE, PAGES};
use super::{BUILDS_TAG, GitHubError, Result, Settings, token, valid_sha};

const MAX_ASSET: u64 = 256 * 1024 * 1024;
const MAX_CHECKSUM: u64 = 512;
/// A download may be slow but never silent: a connection that sends nothing for this long is dropped.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// The cap on one whole download, however steadily it trickles.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
/// Waits before the second, third and fourth attempt of a download that GitHub or the network broke off.
const DOWNLOAD_RETRIES: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
];
/// The one file in the Hub's `.tar.gz` asset.
const HUB_MEMBER: &str = "orbit-hub";
const CHECKSUM_MISMATCH: GitHubError = GitHubError::Invalid("release asset checksum");
const INVALID_ARCHIVE: GitHubError = GitHubError::Invalid("release asset archive");
/// The Hub's own disk failed. Another download would meet the same disk, so this is never retried.
const STORAGE_FAILED: GitHubError = GitHubError::Invalid("release asset storage");

pub use orbit_hub_core::release_assets::Platform;

/// A published build. Only Linux publishes a Hub or the private DNS server, so neither has a platform.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Binary {
    Hub,
    Agent(Platform),
    ConnServer(Platform),
    /// The standalone private DNS server, `orbit-dns`, a bare Linux binary like the Hub's.
    Dns,
}

impl Binary {
    /// The build's current asset name: the Hub's is `orbit-hub-<sha>`, the Conn Server's `conn-server-<sha>`.
    pub fn asset(self, sha: &str) -> String {
        match self {
            Self::Hub => format!("orbit-hub-{sha}-{}", Platform::LinuxX86_64.as_str()),
            Self::Dns => format!(
                "{}-{sha}-{}",
                orbit_proto::dns_binary::BINARY,
                Platform::LinuxX86_64.as_str()
            ),
            Self::Agent(platform) => format!("orbit-agent-{sha}-{}.tar.gz", platform.as_str()),
            Self::ConnServer(platform) => format!("conn-server-{sha}-{}.tar.gz", platform.as_str()),
        }
    }

    /// Every name the build may be published under, preferred first. The Hub's compressed archive comes before the
    /// bare binary. A Hub build from before `orbit-hub-<sha>` was published has only its `orbit-gateway-<sha>` name,
    /// and a Conn Server build from before `conn-server-<sha>` only its `orbit-station-<sha>` one.
    fn published_names(self, sha: &str) -> Vec<String> {
        let name = self.asset(sha);
        match self {
            Self::Hub => vec![
                format!("{name}.tar.gz"),
                name,
                format!("orbit-gateway-{sha}-{}", Platform::LinuxX86_64.as_str()),
            ],
            Self::ConnServer(platform) => vec![
                name,
                format!("orbit-station-{sha}-{}.tar.gz", platform.as_str()),
            ],
            Self::Agent(_) | Self::Dns => vec![name],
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
            client: orbit_http::hardened_client(Duration::from_secs(5), IDLE_TIMEOUT)
                .timeout(DOWNLOAD_TIMEOUT)
                .build()
                .map_err(|_| GitHubError::Unavailable)?,
            assets: HashMap::new(),
        };
        let response = builds
            .get_json(&format!("/releases/tags/{BUILDS_TAG}"))
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(builds);
        }
        let release: Release = json(&response)?;
        for page in 1..=PAGES {
            let path = format!(
                "/releases/{}/assets?per_page={PAGE_SIZE}&page={page}",
                release.id
            );
            let assets: Vec<Asset> = json(&builds.get_json(&path).await?)?;
            if assets.len() > PAGE_SIZE {
                return Err(GitHubError::Unavailable);
            }
            let more = assets.len() == PAGE_SIZE;
            for asset in assets.into_iter().filter(|asset| asset.state == "uploaded") {
                if builds.assets.insert(asset.name.clone(), asset).is_some() {
                    return Err(GitHubError::Unavailable);
                }
            }
            if !more {
                return Ok(builds);
            }
        }
        // A truncated listing cannot prove absence.
        Err(GitHubError::Unavailable)
    }

    fn url(&self, path: &str) -> String {
        format!(
            "{}{}/{}",
            self.api,
            self.repository,
            path.trim_start_matches('/')
        )
    }

    async fn get_json(&self, path: &str) -> Result<orbit_github_api::Response> {
        let api = GitHubApi::resolve_current().await;
        api.send(
            RequestSpec::new("release.assets", Method::GET, self.url(path))
                .bearer_token(self.token.as_str())
                .priority(Priority::Background)
                .cache(CachePolicy::Conditional)
                .body_limit(super::super::BODY_LIMIT),
        )
        .await
        .map_err(|_| GitHubError::Unavailable)
    }

    /// The first published name whose own archive and checksum are both uploaded and `accept`ed. A pair
    /// never takes its archive from one name and its checksum from another.
    fn find_pair(
        &self,
        binary: Binary,
        sha: &str,
        accept: impl Fn(&Asset, &Asset) -> bool,
    ) -> Option<(&Asset, &Asset)> {
        if !valid_sha(sha) {
            return None;
        }
        binary.published_names(sha).into_iter().find_map(|name| {
            let asset = self.assets.get(&name)?;
            let checksum = self.assets.get(&format!("{name}.sha256"))?;
            accept(asset, checksum).then_some((asset, checksum))
        })
    }

    fn uploaded_pair(&self, binary: Binary, sha: &str) -> Option<(&Asset, &Asset)> {
        self.find_pair(binary, sha, |_, _| true)
    }

    fn pair(&self, binary: Binary, sha: &str) -> Option<(&Asset, &Asset)> {
        self.find_pair(binary, sha, |asset, checksum| {
            asset.size > 0
                && asset.size <= MAX_ASSET
                && checksum.size > 0
                && checksum.size <= MAX_CHECKSUM
        })
    }

    pub(super) fn contains(&self, binary: Binary, sha: &str) -> bool {
        self.pair(binary, sha).is_some()
    }

    async fn download_asset(&self, asset: &Asset, max_inline: usize) -> Result<AssetDownload> {
        let api = GitHubApi::resolve_current().await;
        let response = api
            .send(
                RequestSpec::new(
                    "release.assets",
                    Method::GET,
                    self.url(&format!("/releases/assets/{}", asset.id)),
                )
                .accept("application/octet-stream")
                .bearer_token(self.token.as_str())
                .priority(Priority::Background)
                .cache(CachePolicy::Bypass)
                .body_limit(max_inline)
                .timeout(if max_inline > MAX_CHECKSUM as usize {
                    DOWNLOAD_TIMEOUT
                } else {
                    IDLE_TIMEOUT
                }),
            )
            .await
            .map_err(|_| GitHubError::Unavailable)?;
        follow_download(&self.client, response).await
    }

    async fn checksum(&self, asset: &Asset, checksum: &Asset) -> Result<String> {
        let bytes = match self.download_asset(checksum, MAX_CHECKSUM as usize).await? {
            AssetDownload::Inline(bytes) => bytes,
            AssetDownload::Stream(response) => {
                orbit_http::read_bounded_bytes(response, MAX_CHECKSUM as usize)
                    .await
                    .map_err(|_| GitHubError::Unavailable)?
            }
        };
        parse_checksum(&bytes, &asset.name)
    }
}

enum AssetDownload {
    Inline(Vec<u8>),
    Stream(Response),
}

fn json<T: serde::de::DeserializeOwned>(response: &orbit_github_api::Response) -> Result<T> {
    if response.status() != StatusCode::OK {
        return Err(GitHubError::Unavailable);
    }
    response.json().map_err(|_| GitHubError::Unavailable)
}

async fn follow_download(
    client: &Client,
    response: orbit_github_api::Response,
) -> Result<AssetDownload> {
    if matches!(
        response.status(),
        StatusCode::FOUND | StatusCode::TEMPORARY_REDIRECT
    ) {
        let storage = storage_request(client, response.headers())
            .ok_or(GitHubError::Unavailable)?
            .send()
            .await
            .map_err(|_| GitHubError::Unavailable)?;
        return (storage.status() == StatusCode::OK)
            .then_some(AssetDownload::Stream(storage))
            .ok_or(GitHubError::Unavailable);
    }
    (response.status() == StatusCode::OK)
        .then(|| AssetDownload::Inline(response.into_body()))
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
        .map_err(|_| CHECKSUM_MISMATCH)?
        .trim_end_matches(['\r', '\n']);
    let (digest, file) = line.split_once("  ").ok_or(CHECKSUM_MISMATCH)?;
    if file != name
        || digest.len() != 64
        || !digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(CHECKSUM_MISMATCH);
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

    /// Only publication is a precondition. Size, digest and contents are checked by the release job.
    pub async fn hub_published(&self, api: &str, sha: &str) -> Result<bool> {
        Ok(self
            .builds(api)
            .await?
            .uploaded_pair(Binary::Hub, sha)
            .is_some())
    }

    pub async fn checksum(&self, api: &str, binary: Binary, sha: &str) -> Result<Option<String>> {
        let builds = self.builds(api).await?;
        let Some((asset, checksum)) = builds.pair(binary, sha) else {
            return Ok(None);
        };
        builds.checksum(asset, checksum).await.map(Some)
    }

    /// Download into a private temporary file and verify before making the file available. A download that GitHub or
    /// the network broke off starts over up to three times; anything else, such as a wrong checksum, fails at once.
    ///
    /// The Hub's compressed archive is verified against its published checksum, then unpacked: the file and the digest
    /// returned are always those of the bare Hub binary.
    pub async fn download(
        &self,
        api: &str,
        binary: Binary,
        sha: &str,
        directory: &Path,
    ) -> Result<Option<Download>> {
        retry_unavailable(|| self.download_once(api, binary, sha, directory)).await
    }

    async fn download_once(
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
        let file = tempfile::NamedTempFile::new_in(directory).map_err(|_| STORAGE_FAILED)?;
        let mut out = tokio::fs::File::from_std(file.reopen().map_err(|_| STORAGE_FAILED)?);
        let max_inline = usize::try_from(asset.size.min(MAX_ASSET)).unwrap_or(usize::MAX);
        let mut digest = Sha256::new();
        let mut size = 0u64;
        match builds.download_asset(asset, max_inline).await? {
            AssetDownload::Inline(bytes) => {
                size = bytes.len() as u64;
                digest.update(&bytes);
                out.write_all(&bytes).await.map_err(|_| STORAGE_FAILED)?;
            }
            AssetDownload::Stream(mut response) => {
                while let Some(chunk) = response
                    .chunk()
                    .await
                    .map_err(|_| GitHubError::Unavailable)?
                {
                    size += chunk.len() as u64;
                    if size > asset.size {
                        return Err(CHECKSUM_MISMATCH);
                    }
                    digest.update(&chunk);
                    out.write_all(&chunk).await.map_err(|_| STORAGE_FAILED)?;
                }
            }
        }
        out.flush().await.map_err(|_| STORAGE_FAILED)?;
        if size != asset.size || format!("{:x}", digest.finalize()) != sha256 {
            return Err(CHECKSUM_MISMATCH);
        }
        let download = Download { file, sha256 };
        if binary != Binary::Hub || !asset.name.ends_with(".tar.gz") {
            return Ok(Some(download));
        }
        let directory = directory.to_owned();
        tokio::task::spawn_blocking(move || unpack_hub(&download, &directory, MAX_ASSET))
            .await
            .map_err(|_| STORAGE_FAILED)?
            .map(Some)
    }
}

/// Runs `attempt` again after each of [`DOWNLOAD_RETRIES`] while it ends in [`GitHubError::Unavailable`].
async fn retry_unavailable<T, F>(mut attempt: impl FnMut() -> F) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    for delay in DOWNLOAD_RETRIES {
        match attempt().await {
            Err(GitHubError::Unavailable) => {
                tracing::warn!(
                    retry_in_secs = delay.as_secs(),
                    "a release download was broken off; starting it over"
                );
                tokio::time::sleep(delay).await;
            }
            result => return result,
        }
    }
    attempt().await
}

/// Unpacks the Hub binary, at most `max` bytes, from its verified archive, which holds nothing else.
fn unpack_hub(archive: &Download, directory: &Path, max: u64) -> Result<Download> {
    let packed = archive.file.reopen().map_err(|_| STORAGE_FAILED)?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(packed));
    let mut entries = archive.entries().map_err(|_| INVALID_ARCHIVE)?.raw(true);
    let mut entry = entries
        .next()
        .ok_or(INVALID_ARCHIVE)?
        .map_err(|_| INVALID_ARCHIVE)?;
    if entry.path_bytes() != HUB_MEMBER.as_bytes()
        || !entry.header().entry_type().is_file()
        || !(1..=max).contains(&entry.size())
    {
        return Err(INVALID_ARCHIVE);
    }
    let mut file = tempfile::NamedTempFile::new_in(directory).map_err(|_| STORAGE_FAILED)?;
    let mut digest = Sha256::new();
    let mut size = 0u64;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = entry.read(&mut buffer).map_err(|_| INVALID_ARCHIVE)?;
        if read == 0 {
            break;
        }
        size += read as u64;
        digest.update(&buffer[..read]);
        file.write_all(&buffer[..read])
            .map_err(|_| STORAGE_FAILED)?;
    }
    if size != entry.size() || entries.next().is_some() {
        return Err(INVALID_ARCHIVE);
    }
    file.flush().map_err(|_| STORAGE_FAILED)?;
    Ok(Download {
        file,
        sha256: format!("{:x}", digest.finalize()),
    })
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
            Binary::Hub.asset(&sha),
            format!("orbit-hub-{sha}-linux-x86_64")
        );
        assert_eq!(
            Binary::Agent(Platform::LinuxX86_64).asset(&sha),
            format!("orbit-agent-{sha}-linux-x86_64.tar.gz")
        );
        assert_eq!(
            Binary::Agent(Platform::DarwinArm64).asset(&sha),
            format!("orbit-agent-{sha}-darwin-arm64.tar.gz")
        );
        assert_eq!(
            Binary::ConnServer(Platform::LinuxX86_64).asset(&sha),
            format!("conn-server-{sha}-linux-x86_64.tar.gz")
        );
        assert_eq!(
            Binary::Dns.asset(&sha),
            format!("orbit-dns-{sha}-linux-x86_64")
        );
    }

    #[test]
    fn renamed_pairs_prefer_the_new_name_and_never_mix_names() {
        let linux = Platform::LinuxX86_64;
        for (binary, new, old, suffix) in [
            (
                Binary::ConnServer(linux),
                "conn-server",
                "orbit-station",
                ".tar.gz",
            ),
            (Binary::Hub, "orbit-hub", "orbit-gateway", ""),
        ] {
            assert_renamed_pairs(binary, new, old, suffix);
        }
    }

    #[test]
    fn a_compressed_hub_is_preferred_and_the_bare_binary_still_counts() {
        let sha = "a".repeat(40);
        let bare = Binary::Hub.asset(&sha);
        assert_eq!(
            Binary::Hub.published_names(&sha)[..2],
            [format!("{bare}.tar.gz"), bare]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_broken_off_download_starts_over_three_times_and_a_bad_one_never_does() {
        let attempts = std::cell::Cell::new(0);
        let run = |fail: usize, error: GitHubError| {
            attempts.set(0);
            let attempts = &attempts;
            retry_unavailable(move || {
                attempts.set(attempts.get() + 1);
                let result = if attempts.get() <= fail {
                    Err(error)
                } else {
                    Ok(())
                };
                async move { result }
            })
        };
        let started = tokio::time::Instant::now();
        assert_eq!(run(3, GitHubError::Unavailable).await, Ok(()));
        assert_eq!(attempts.get(), 4);
        assert_eq!(started.elapsed(), Duration::from_secs(17));
        assert_eq!(
            run(9, GitHubError::Unavailable).await,
            Err(GitHubError::Unavailable)
        );
        assert_eq!(attempts.get(), 4);
        for terminal in [CHECKSUM_MISMATCH, INVALID_ARCHIVE, STORAGE_FAILED] {
            assert_eq!(run(9, terminal).await, Err(terminal));
            assert_eq!(attempts.get(), 1);
        }
    }

    fn hub_archive(members: &[(&str, &[u8])]) -> Download {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(
            &mut file,
            flate2::Compression::fast(),
        ));
        for (name, bytes) in members {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o755);
            archive.append_data(&mut header, name, *bytes).unwrap();
        }
        archive.into_inner().unwrap().finish().unwrap();
        Download {
            file,
            sha256: String::new(),
        }
    }

    #[test]
    fn a_hub_archive_yields_the_binary_with_its_own_digest() {
        let directory = tempfile::tempdir().unwrap();
        let unpack = |members: &[(&str, &[u8])], max| {
            unpack_hub(&hub_archive(members), directory.path(), max)
        };
        let hub = unpack(&[("orbit-hub", b"hub bytes")], 9).unwrap();
        assert_eq!(std::fs::read(hub.file.path()).unwrap(), b"hub bytes");
        assert_eq!(hub.sha256, format!("{:x}", Sha256::digest(b"hub bytes")));
        for members in [
            &[][..],
            &[("other", &b"hub bytes"[..])],
            &[("orbit-hub", b"")],
            &[("orbit-hub", b"over the limit")],
            &[("orbit-hub", b"hub bytes"), ("other", b"x")],
        ] {
            assert_eq!(unpack(members, 9).unwrap_err(), INVALID_ARCHIVE);
        }
        let mut broken = tempfile::NamedTempFile::new().unwrap();
        broken.write_all(b"not gzip").unwrap();
        let broken = Download {
            file: broken,
            sha256: String::new(),
        };
        assert_eq!(
            unpack_hub(&broken, directory.path(), 9).unwrap_err(),
            INVALID_ARCHIVE
        );
    }

    fn assert_renamed_pairs(binary: Binary, new: &str, old: &str, suffix: &str) {
        let sha = "a".repeat(40);
        let new = format!("{new}-{sha}-linux-x86_64{suffix}");
        let old = format!("{old}-{sha}-linux-x86_64{suffix}");
        let (new_sum, old_sum) = (format!("{new}.sha256"), format!("{old}.sha256"));
        let found = |assets: &[(&str, u64)]| {
            let builds = Builds {
                api: String::new(),
                repository: String::new(),
                token: Zeroizing::new(String::new()),
                client: orbit_http::hardened_client(Duration::from_secs(1), Duration::from_secs(1))
                    .build()
                    .unwrap(),
                assets: assets
                    .iter()
                    .map(|&(name, size)| {
                        let asset = Asset {
                            id: 1,
                            name: name.into(),
                            state: "uploaded".into(),
                            size,
                        };
                        (name.to_owned(), asset)
                    })
                    .collect(),
            };
            builds
                .pair(binary, &sha)
                .map(|(asset, checksum)| (asset.name.clone(), checksum.name.clone()))
        };
        let new_pair = Some((new.clone(), new_sum.clone()));
        let old_pair = Some((old.clone(), old_sum.clone()));
        let both = [(&*new, 9), (&*new_sum, 9), (&*old, 9), (&*old_sum, 9)];
        assert_eq!(found(&both), new_pair);
        assert_eq!(found(&both[2..]), old_pair);
        // An incomplete or unusable new pair falls back to the whole old one.
        assert_eq!(found(&[both[0], both[2], both[3]]), old_pair);
        assert_eq!(found(&[(&*new, 0), both[1], both[2], both[3]]), old_pair);
        // An archive under one name and a checksum under the other is no pair.
        assert_eq!(found(&[both[0], both[3]]), None);
        assert_eq!(found(&[both[1], both[2]]), None);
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
