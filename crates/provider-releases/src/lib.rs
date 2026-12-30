//! The newest releases of the provider CLIs, the Claude Agent SDK and the AI Router, compared with what this build
//! approves. `docs/flows/provider/check.mmd` is the Hub Operation that reads them.
//!
//! Metadata only. It never fetches a URL supplied by a response or a pin, and downloads no release.

use std::{env, time::Duration};

use anyhow::{Context, Result, ensure};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use orbit_core_yaml::{
    approved::{AI_ROUTER_REPOSITORY, ai_router_url},
    github::Release as GitHubRelease,
    provider, recipe,
};
use reqwest::Client;
use semver::Version;
use serde::{Deserialize, de::DeserializeOwned};

/// The version of the Claude Agent SDK that Conn Server runs. A deployed Hub has no checkout, so its build carries it.
const SDK_LOCK: &str = include_str!("../../../conn/apps/server/helpers/sdk-host/package-lock.json");

/// Serves every vendor feed instead of the vendors: `<URL>/<vendor host>/<path>`. For proofs.
pub const STAND_IN: &str = "ORBIT_PROVIDER_FEEDS_URL";

const CODEX_REPO: &str = "openai/codex";
const CODEX_TAG: &str = "rust-v";
const CODEX_LINUX: &str = "codex-package-x86_64-unknown-linux-musl.tar.gz";
const CODEX_LINUX_ARM64: &str = "codex-package-aarch64-unknown-linux-musl.tar.gz";
const CODEX_DARWIN: &str = "codex-package-aarch64-apple-darwin.tar.gz";

const CLI: &str = "claude-code-linux-x64";
const CLI_ARM64: &str = "claude-code-linux-arm64";
const DARWIN_CLI: &str = "claude-code-darwin-arm64";
const SDK: &str = "claude-agent-sdk";
const REGISTRY: &str = "https://registry.npmjs.org/@anthropic-ai";
const GROK: &str = "https://x.ai/cli/unified";
const MANIFEST: &str = "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/linux_amd64.json";
const ARM64_MANIFEST: &str = "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/linux_arm64.json";
const DARWIN_MANIFEST: &str = "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/darwin_arm64.json";

/// A vendor release that Orbit approves by version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Vendor {
    /// The Claude Code CLI.
    ClaudeCode,
    /// The Codex CLI.
    Codex,
    /// The Antigravity CLI.
    Antigravity,
    /// The Grok Unified CLI.
    Grok,
    /// The Claude Agent SDK of Conn Server.
    ClaudeAgentSdk,
    /// The AI Router (`CLIProxyAPI`).
    AiRouter,
}

/// A vendor's release: its version, and its Linux x64 download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// The stable version.
    pub version: Version,
    /// The exact download of this version.
    pub url: String,
    /// The digest its source publishes: `sha256:<hex>`, `sha512:<hex>` or npm's `sha512-<base64>`.
    pub integrity: String,
    /// The Linux arm64 download. Only the CLIs have one.
    pub linux_arm64: Option<Download>,
    /// The macOS arm64 download. Only the CLIs have one.
    pub darwin_arm64: Option<Download>,
}

/// One platform's download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download {
    /// The exact download.
    pub url: String,
    /// The digest its source publishes.
    pub integrity: String,
}

/// A release newer than the one this build approves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    /// The approved version.
    pub current: Version,
    /// The vendor's newest release.
    pub release: Release,
}

/// Which side a digest comes from: Core YAML records SHA-256, and some vendors publish only SHA-512.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Pin,
    Vendor,
}

impl Release {
    fn with_platforms(mut self, linux_arm64: Self, darwin: Self) -> Result<Self> {
        ensure!(
            self.version == linux_arm64.version,
            "Linux x64 and Linux arm64 versions differ"
        );
        ensure!(
            self.version == darwin.version,
            "Linux and Darwin versions differ"
        );
        self.linux_arm64 = Some(Download {
            url: linux_arm64.url,
            integrity: linux_arm64.integrity,
        });
        self.darwin_arm64 = Some(Download {
            url: darwin.url,
            integrity: darwin.integrity,
        });
        Ok(self)
    }
}

fn stable(version: &Version) -> Result<()> {
    ensure!(
        version.pre.is_empty() && version.build.is_empty(),
        "expected stable version"
    );
    Ok(())
}

fn hex(value: &str, digits: usize) -> bool {
    value.len() == digits
        && value
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

impl Vendor {
    /// Every vendor, in the order a check reports them.
    pub const ALL: [Self; 6] = [
        Self::ClaudeCode,
        Self::Codex,
        Self::Antigravity,
        Self::Grok,
        Self::ClaudeAgentSdk,
        Self::AiRouter,
    ];

    /// The name Core YAML, the check and its task use.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Antigravity => "agy",
            Self::Grok => "grok",
            Self::ClaudeAgentSdk => SDK,
            Self::AiRouter => "ai-router",
        }
    }

    /// The version this build approves.
    ///
    /// # Errors
    ///
    /// Refuses an invalid pin, which this crate's tests rule out.
    pub fn approved(self) -> Result<Version> {
        Ok(self.pin()?.version)
    }

    /// The release this build approves.
    fn pin(self) -> Result<Release> {
        let pin = match self {
            Self::ClaudeAgentSdk => sdk_pin()?,
            Self::AiRouter => {
                let approved = &recipe().approved.ai_router;
                Release {
                    version: approved.version.parse().context("invalid pin version")?,
                    url: approved.url.clone(),
                    integrity: format!("sha256:{}", approved.sha256),
                    linux_arm64: None,
                    darwin_arm64: None,
                }
            }
            Self::ClaudeCode | Self::Codex | Self::Antigravity | Self::Grok => {
                recipe_pin(self.name())?
            }
        };
        self.validate(&pin, Source::Pin)?;
        Ok(pin)
    }

    /// The vendor's newest release, from `fetch`. It takes an owned URL, so that its future is `Send` in a Hub job.
    async fn latest<F>(self, fetch: impl Fn(String) -> F) -> Result<Release>
    where
        F: Future<Output = Result<Vec<u8>>>,
    {
        let release = match self {
            Self::Codex => codex(&fetch(latest_release(CODEX_REPO)).await?),
            Self::AiRouter => ai_router(&fetch(latest_release(AI_ROUTER_REPOSITORY)).await?),
            Self::ClaudeCode => {
                let bytes = fetch(format!("{REGISTRY}/{CLI}/latest"))
                    .await
                    .context("Linux npm request failed")?;
                let linux = npm(CLI, &bytes).context("invalid Linux npm metadata")?;
                let bytes = fetch(format!("{REGISTRY}/{CLI_ARM64}/latest"))
                    .await
                    .context("Linux arm64 npm request failed")?;
                let linux_arm64 =
                    npm(CLI_ARM64, &bytes).context("invalid Linux arm64 npm metadata")?;
                let bytes = fetch(format!("{REGISTRY}/{DARWIN_CLI}/latest"))
                    .await
                    .context("Darwin npm request failed")?;
                let darwin = npm(DARWIN_CLI, &bytes).context("invalid Darwin npm metadata")?;
                linux.with_platforms(linux_arm64, darwin)
            }
            Self::ClaudeAgentSdk => npm(SDK, &fetch(format!("{REGISTRY}/{SDK}/latest")).await?),
            Self::Grok => {
                let bytes = fetch(format!("{GROK}/latest")).await?;
                let version: Version = std::str::from_utf8(&bytes)
                    .context("invalid Grok version")?
                    .trim()
                    .parse()
                    .context("invalid Grok version")?;
                stable(&version)?;
                let checksum = async |target: &'static str| {
                    let file = format!("agent-host-{version}-{target}");
                    let bytes = fetch(format!("{GROK}/{file}.sha256")).await?;
                    grok(version.clone(), &file, &bytes)
                };
                let linux = checksum("linux-x86_64")
                    .await
                    .context("invalid Linux Grok checksum")?;
                let linux_arm64 = checksum("linux-aarch64")
                    .await
                    .context("invalid Linux arm64 Grok checksum")?;
                let darwin = checksum("macos-aarch64")
                    .await
                    .context("invalid Darwin Grok checksum")?;
                linux.with_platforms(linux_arm64, darwin)
            }
            Self::Antigravity => {
                let bytes = fetch(MANIFEST.to_owned())
                    .await
                    .context("Linux manifest request failed")?;
                let linux = antigravity(&bytes).context("invalid Linux manifest")?;
                let bytes = fetch(ARM64_MANIFEST.to_owned())
                    .await
                    .context("Linux arm64 manifest request failed")?;
                let linux_arm64 = antigravity(&bytes).context("invalid Linux arm64 manifest")?;
                let bytes = fetch(DARWIN_MANIFEST.to_owned())
                    .await
                    .context("Darwin manifest request failed")?;
                let darwin = antigravity(&bytes).context("invalid Darwin manifest")?;
                linux.with_platforms(linux_arm64, darwin)
            }
        }?;
        self.validate(&release, Source::Vendor)?;
        Ok(release)
    }

    fn validate(self, release: &Release, source: Source) -> Result<()> {
        stable(&release.version)?;
        self.validate_digest(&release.integrity, source)?;
        let version = &release.version;
        let expected = match self {
            Self::ClaudeAgentSdk => format!("{REGISTRY}/{SDK}/-/{SDK}-{version}.tgz"),
            Self::AiRouter => ai_router_url(&version.to_string()),
            Self::ClaudeCode | Self::Codex | Self::Antigravity | Self::Grok => {
                let (expected_arm64, expected_darwin) =
                    provider::platform_urls(self.name(), &version.to_string(), &release.url)?;
                let arm64 = release
                    .linux_arm64
                    .as_ref()
                    .context("missing Linux arm64 artifact")?;
                let mac = release
                    .darwin_arm64
                    .as_ref()
                    .context("missing Darwin artifact")?;
                ensure!(
                    arm64.url == expected_arm64,
                    "unexpected Linux arm64 artifact URL or target"
                );
                ensure!(
                    mac.url == expected_darwin,
                    "unexpected Darwin artifact URL or target"
                );
                ensure!(
                    arm64.integrity != release.integrity
                        && mac.integrity != release.integrity
                        && arm64.integrity != mac.integrity,
                    "identical platform digests"
                );
                self.validate_digest(&arm64.integrity, source)
                    .context("invalid Linux arm64 integrity")?;
                return self
                    .validate_digest(&mac.integrity, source)
                    .context("invalid Darwin integrity");
            }
        };
        ensure!(
            release.linux_arm64.is_none()
                && release.darwin_arm64.is_none()
                && release.url == expected,
            "unexpected artifact"
        );
        Ok(())
    }

    fn validate_digest(self, integrity: &str, source: Source) -> Result<()> {
        let sha256 = |value: &str| value.strip_prefix("sha256:").is_some_and(|s| hex(s, 64));
        let sha512_hex = |value: &str| value.strip_prefix("sha512:").is_some_and(|s| hex(s, 128));
        let sha512_sri = |value: &str| {
            value
                .strip_prefix("sha512-")
                .and_then(|s| BASE64_STANDARD.decode(s).ok())
                .is_some_and(|d| d.len() == 64)
        };
        let valid = match (self, source) {
            (Self::ClaudeAgentSdk, _) | (Self::ClaudeCode, Source::Vendor) => sha512_sri(integrity),
            (Self::Antigravity, Source::Vendor) => sha512_hex(integrity),
            (Self::Codex | Self::Grok | Self::AiRouter, _)
            | (Self::ClaudeCode | Self::Antigravity, Source::Pin) => sha256(integrity),
        };
        ensure!(valid, "invalid integrity");
        Ok(())
    }

    /// `latest` when it is newer than `pin`. An older release, or other bytes under the approved version, is a feed
    /// nobody can trust, never "nothing new".
    fn compare(self, pin: Release, latest: Release) -> Result<Option<Update>> {
        ensure!(
            latest.version >= pin.version,
            "the vendor's newest version is older than the approved one"
        );
        if latest.version > pin.version {
            return Ok(Some(Update {
                current: pin.version,
                release: latest,
            }));
        }
        ensure!(
            latest.url == pin.url
                && latest.linux_arm64.as_ref().map(|d| d.url.as_str())
                    == pin.linux_arm64.as_ref().map(|d| d.url.as_str())
                && latest.darwin_arm64.as_ref().map(|d| d.url.as_str())
                    == pin.darwin_arm64.as_ref().map(|d| d.url.as_str()),
            "the download of the approved version changed"
        );
        // Core YAML holds SHA-256 where these two vendors publish SHA-512 of the same file.
        ensure!(
            matches!(self, Self::ClaudeCode | Self::Antigravity) || latest == pin,
            "the digest of the approved version changed"
        );
        Ok(None)
    }
}

/// Reads the vendors' release feeds.
#[derive(Debug, Clone)]
pub struct Feeds {
    http: Client,
    stand_in: Option<String>,
}

impl Feeds {
    /// The vendors' own feeds, or the ones [`STAND_IN`] names.
    ///
    /// # Errors
    ///
    /// Refuses an invalid `HTTPS_PROXY` or a stand-in that is no HTTP URL.
    pub fn from_env() -> Result<Self> {
        match env::var(STAND_IN) {
            Ok(url) => Self::stand_in(&url),
            Err(_) => Self::vendors(),
        }
    }

    fn vendors() -> Result<Self> {
        let mut builder = hardened();
        // Feature Instances reach public HTTPS only through their egress proxy.
        if let Ok(proxy) = env::var("HTTPS_PROXY") {
            builder = builder.proxy(reqwest::Proxy::https(proxy).context("invalid HTTPS proxy")?);
        }
        Ok(Self {
            http: builder.build().context("cannot create HTTP client")?,
            stand_in: None,
        })
    }

    /// One server that answers for every vendor, at `<url>/<vendor host>/<path>`.
    ///
    /// # Errors
    ///
    /// Refuses anything but an HTTP or HTTPS URL.
    pub fn stand_in(url: &str) -> Result<Self> {
        ensure!(
            reqwest::Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https")),
            "{STAND_IN} must be an HTTP URL"
        );
        Ok(Self {
            http: hardened().build().context("cannot create HTTP client")?,
            stand_in: Some(url.trim_end_matches('/').to_owned()),
        })
    }

    /// The vendor's newest release when it is newer than the one this build approves.
    ///
    /// # Errors
    ///
    /// Any failure leaves it unknown whether there is one. The outer message holds no text of the vendor.
    pub async fn update(&self, vendor: Vendor) -> Result<Option<Update>> {
        let latest = vendor.latest(|url| self.fetch(url)).await?;
        vendor.compare(vendor.pin()?, latest)
    }

    async fn fetch(&self, url: String) -> Result<Vec<u8>> {
        let request = match (&self.stand_in, url.strip_prefix("https://")) {
            (Some(stand_in), Some(path)) => self.http.get(format!("{stand_in}/{path}")),
            _ => self.http.get(url),
        };
        let response = request.send().await.context("metadata request failed")?;
        ensure!(
            response.status() == 200,
            "metadata HTTP {}",
            response.status().as_u16()
        );
        orbit_http::read_bounded_bytes(response, 1024 * 1024)
            .await
            .context("invalid or oversized metadata")
    }
}

fn hardened() -> reqwest::ClientBuilder {
    orbit_http::hardened_client(Duration::from_secs(5), Duration::from_secs(10))
        .user_agent("orbit-provider-releases")
        .timeout(Duration::from_secs(20))
}

fn latest_release(repository: &str) -> String {
    format!("https://api.github.com/repos/{repository}/releases/latest")
}

fn sdk_pin() -> Result<Release> {
    #[derive(Deserialize)]
    struct LockedSdk {
        version: Version,
        resolved: String,
        integrity: String,
    }
    let lock: serde_json::Value = json(SDK_LOCK.as_bytes())?;
    let package = &lock["packages"]["node_modules/@anthropic-ai/claude-agent-sdk"];
    let sdk: LockedSdk = serde_json::from_value(package.clone()).context("invalid SDK pin")?;
    Ok(Release {
        version: sdk.version,
        url: sdk.resolved,
        integrity: sdk.integrity,
        linux_arm64: None,
        darwin_arm64: None,
    })
}

fn recipe_pin(name: &str) -> Result<Release> {
    let key = provider::linux_key(name).context("unknown CLI provider")?;
    let package = recipe().packages.get(name).context("missing package")?;
    let artifact = package.artifacts.get(key).context("missing artifact")?;
    let arm64 = package
        .artifacts
        .get(&format!("{key}_LINUX_ARM64"))
        .context("missing Linux arm64 artifact")?;
    let mac = package
        .artifacts
        .get(&format!("{key}_DARWIN_ARM64"))
        .context("missing Darwin artifact")?;
    Ok(Release {
        version: package
            .version
            .as_deref()
            .context("missing version")?
            .parse()
            .context("invalid pin version")?,
        url: artifact.url.clone(),
        integrity: format!("sha256:{}", artifact.sha256),
        linux_arm64: Some(Download {
            url: arm64.url.clone(),
            integrity: format!("sha256:{}", arm64.sha256),
        }),
        darwin_arm64: Some(Download {
            url: mac.url.clone(),
            integrity: format!("sha256:{}", mac.sha256),
        }),
    })
}

fn json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).context("invalid or incomplete metadata")
}

/// The published release's version, from a tag of `prefix` and the version.
fn published(release: &GitHubRelease, prefix: &str) -> Result<Version> {
    ensure!(
        !release.draft && !release.prerelease,
        "unpublished or prerelease"
    );
    let version = release
        .tag_name
        .strip_prefix(prefix)
        .context("unexpected release tag")?
        .parse()
        .context("invalid release version")?;
    stable(&version)?;
    Ok(version)
}

fn github_asset(
    release: &GitHubRelease,
    repository: &str,
    version: &Version,
    name: &str,
) -> Result<Release> {
    ensure!(
        release.assets.iter().filter(|a| a.name == name).count() == 1,
        "missing or duplicate asset"
    );
    let (url, digest) = release.asset(repository, version, name)?;
    Ok(Release {
        version: version.clone(),
        url,
        integrity: format!("sha256:{digest}"),
        linux_arm64: None,
        darwin_arm64: None,
    })
}

fn codex(bytes: &[u8]) -> Result<Release> {
    let release: GitHubRelease = json(bytes)?;
    let version = published(&release, CODEX_TAG)?;
    let asset = |name| github_asset(&release, CODEX_REPO, &version, name);
    asset(CODEX_LINUX)
        .context("invalid Codex Linux asset or digest")?
        .with_platforms(
            asset(CODEX_LINUX_ARM64).context("invalid Codex Linux arm64 asset or digest")?,
            asset(CODEX_DARWIN).context("invalid Codex Darwin asset or digest")?,
        )
}

fn ai_router(bytes: &[u8]) -> Result<Release> {
    let release: GitHubRelease = json(bytes)?;
    let version = published(&release, "v")?;
    let name = format!("CLIProxyAPI_{version}_linux_amd64.tar.gz");
    github_asset(&release, AI_ROUTER_REPOSITORY, &version, &name)
        .context("invalid AI Router asset or digest")
}

fn npm(name: &str, bytes: &[u8]) -> Result<Release> {
    #[derive(Deserialize)]
    struct Package {
        name: String,
        version: Version,
        os: Option<Vec<String>>,
        cpu: Option<Vec<String>>,
        libc: Option<Vec<String>>,
        dist: Dist,
    }
    #[derive(Deserialize)]
    struct Dist {
        tarball: String,
        integrity: String,
    }
    let package: Package = json(bytes)?;
    ensure!(
        package.name == format!("@anthropic-ai/{name}"),
        "unexpected npm package"
    );
    let platform = match name {
        CLI => (Some("linux"), Some("x64"), Some("glibc")),
        CLI_ARM64 => (Some("linux"), Some("arm64"), Some("glibc")),
        DARWIN_CLI => (Some("darwin"), Some("arm64"), None),
        _ => (None, None, None),
    };
    for (field, expected) in [
        (package.os, platform.0),
        (package.cpu, platform.1),
        (package.libc, platform.2),
    ] {
        ensure!(
            match (field, expected) {
                (None, None) => true,
                (Some(values), Some(value)) => values == [value],
                _ => false,
            },
            "wrong npm platform"
        );
    }
    Ok(Release {
        version: package.version,
        url: package.dist.tarball,
        integrity: package.dist.integrity,
        linux_arm64: None,
        darwin_arm64: None,
    })
}

fn grok(version: Version, file: &str, bytes: &[u8]) -> Result<Release> {
    let mut fields = std::str::from_utf8(bytes)
        .context("invalid checksum")?
        .split_whitespace();
    let sha256 = fields.next().context("missing checksum")?;
    ensure!(
        fields.next() == Some(file) && fields.next().is_none(),
        "wrong Grok checksum target"
    );
    Ok(Release {
        version,
        url: format!("{GROK}/{file}"),
        integrity: format!("sha256:{sha256}"),
        linux_arm64: None,
        darwin_arm64: None,
    })
}

fn antigravity(bytes: &[u8]) -> Result<Release> {
    #[derive(Deserialize)]
    struct Manifest {
        version: Version,
        url: String,
        sha512: String,
    }
    let Manifest {
        version,
        url,
        sha512,
    } = json(bytes)?;
    Ok(Release {
        version,
        url,
        integrity: format!("sha512:{sha512}"),
        linux_arm64: None,
        darwin_arm64: None,
    })
}

#[cfg(test)]
mod tests;
