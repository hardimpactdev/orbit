//! Metadata only. Never fetch a URL supplied by a response or a local pin.

#[path = "../nightly/asset.rs"]
mod asset;

use std::{env, fs, time::Duration};

use anyhow::{Context, Result, ensure};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use orbit_core_yaml::{Recipe, SOURCE, provider};
use reqwest::Client;
use semver::Version;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use asset::GitHubRelease;

const CODEX_REPO: &str = "openai/codex";
const CODEX_TAG: &str = "rust-v";
const CODEX_LINUX: &str = "codex-package-x86_64-unknown-linux-musl.tar.gz";
const CODEX_DARWIN: &str = "codex-package-aarch64-apple-darwin.tar.gz";

const CLI: &str = "claude-code-linux-x64";
const DARWIN_CLI: &str = "claude-code-darwin-arm64";
const SDK: &str = "claude-agent-sdk";
const REGISTRY: &str = "https://registry.npmjs.org/@anthropic-ai";
const GROK: &str = "https://x.ai/cli/unified";
const MANIFEST: &str = "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/linux_amd64.json";
const DARWIN_MANIFEST: &str = "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/darwin_arm64.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Provider {
    Codex,
    ClaudeCode,
    ClaudeAgentSdk,
    GrokUnified,
    Antigravity,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Release {
    pub version: Version,
    pub url: String,
    pub integrity: String,
    // Preserve the Linux fields, serialization order and checksum used by Conn's proof tools.
    // Only the SDK and historical Linux-only observations omit this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub darwin_arm64: Option<Download>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Download {
    pub url: String,
    pub integrity: String,
}

impl Release {
    fn pair(mut self, darwin: Self) -> Result<Self> {
        ensure!(
            self.version == darwin.version,
            "Linux and Darwin versions differ"
        );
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

impl Provider {
    fn package(self) -> Option<&'static str> {
        match self {
            Self::Codex => Some("codex"),
            Self::ClaudeCode => Some("claude-code"),
            Self::GrokUnified => Some("grok"),
            Self::Antigravity => Some("agy"),
            Self::ClaudeAgentSdk => None,
        }
    }

    // Only saved pre-pair observations can have a Linux CLI without Darwin.
    pub(super) fn validate(self, release: &Release, source: Source) -> Result<()> {
        stable(&release.version)?;
        let source = if source == Source::Baseline && release.darwin_arm64.is_some() {
            Source::Pin
        } else {
            source
        };
        self.validate_digest(&release.integrity, source)?;
        let version = &release.version;
        if let Some(name) = self.package() {
            let expected = provider::darwin_url(name, &version.to_string(), &release.url)?;
            if let Some(mac) = &release.darwin_arm64 {
                ensure!(
                    mac.url == expected,
                    "unexpected Darwin artifact URL or target"
                );
                ensure!(
                    mac.integrity != release.integrity,
                    "identical platform digests"
                );
                self.validate_digest(&mac.integrity, source)
                    .context("invalid Darwin integrity")?;
            }
        } else {
            ensure!(
                release.darwin_arm64.is_none()
                    && release.url == format!("{REGISTRY}/{SDK}/-/{SDK}-{version}.tgz"),
                "unexpected SDK artifact"
            );
        }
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
        let valid_digest = match (self, source) {
            (Self::ClaudeAgentSdk, _) | (Self::ClaudeCode, Source::Vendor) => sha512_sri(integrity),
            (Self::Antigravity, Source::Vendor) => sha512_hex(integrity),
            // Saved baselines may hold an earlier unpinned Antigravity observation (vendor SHA-512)
            // before migrating to the checked-in core.yaml pin (recipe SHA-256).
            (Self::Antigravity, Source::Baseline) => sha256(integrity) || sha512_hex(integrity),
            (Self::Codex | Self::GrokUnified, _)
            | (Self::ClaudeCode, Source::Pin | Source::Baseline)
            | (Self::Antigravity, Source::Pin) => sha256(integrity),
        };
        ensure!(valid_digest, "invalid integrity");
        Ok(())
    }

    pub(super) fn pin(self) -> Result<Release> {
        let pin = if let Some(name) = self.package() {
            recipe_pin(name)?
        } else {
            #[derive(Deserialize)]
            struct LockedSdk {
                version: Version,
                resolved: String,
                integrity: String,
            }
            let bytes = fs::read(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../conn/apps/server/helpers/sdk-host/package-lock.json"
            ))
            .context("cannot read SDK lock")?;
            let lock: serde_json::Value = json(&bytes)?;
            let package = &lock["packages"]["node_modules/@anthropic-ai/claude-agent-sdk"];
            let sdk: LockedSdk =
                serde_json::from_value(package.clone()).context("invalid SDK pin")?;
            Release {
                version: sdk.version,
                url: sdk.resolved,
                integrity: sdk.integrity,
                darwin_arm64: None,
            }
        };
        self.validate(&pin, Source::Pin)?;
        Ok(pin)
    }

    pub(super) async fn latest(
        self,
        fetch: impl AsyncFn(&str) -> Result<Vec<u8>>,
    ) -> Result<Release> {
        let release = match self {
            Self::Codex => codex(
                &fetch(&format!(
                    "https://api.github.com/repos/{CODEX_REPO}/releases/latest"
                ))
                .await?,
            ),
            Self::ClaudeCode => {
                let bytes = fetch(&format!("{REGISTRY}/{CLI}/latest"))
                    .await
                    .context("Linux npm request failed")?;
                let linux = npm(CLI, &bytes).context("invalid Linux npm metadata")?;
                let bytes = fetch(&format!("{REGISTRY}/{DARWIN_CLI}/latest"))
                    .await
                    .context("Darwin npm request failed")?;
                linux.pair(npm(DARWIN_CLI, &bytes).context("invalid Darwin npm metadata")?)
            }
            Self::ClaudeAgentSdk => npm(SDK, &fetch(&format!("{REGISTRY}/{SDK}/latest")).await?),
            Self::GrokUnified => {
                let bytes = fetch(&format!("{GROK}/latest")).await?;
                let version: Version = std::str::from_utf8(&bytes)
                    .context("invalid Grok version")?
                    .trim()
                    .parse()
                    .context("invalid Grok version")?;
                stable(&version)?;
                let checksum = async |target: &str| {
                    let file = format!("agent-host-{version}-{target}");
                    let bytes = fetch(&format!("{GROK}/{file}.sha256")).await?;
                    grok(version.clone(), &file, &bytes)
                };
                let linux = checksum("linux-x86_64")
                    .await
                    .context("invalid Linux Grok checksum")?;
                linux.pair(
                    checksum("macos-aarch64")
                        .await
                        .context("invalid Darwin Grok checksum")?,
                )
            }
            Self::Antigravity => {
                let bytes = fetch(MANIFEST)
                    .await
                    .context("Linux manifest request failed")?;
                let linux = antigravity(&bytes).context("invalid Linux manifest")?;
                let bytes = fetch(DARWIN_MANIFEST)
                    .await
                    .context("Darwin manifest request failed")?;
                linux.pair(antigravity(&bytes).context("invalid Darwin manifest")?)
            }
        }?;
        self.validate(&release, Source::Vendor)?;
        Ok(release)
    }
}

fn recipe_pin(name: &str) -> Result<Release> {
    let key = provider::linux_key(name).context("unknown CLI provider")?;
    let recipe = Recipe::parse(SOURCE).context("invalid core.yaml")?;
    let package = recipe.packages.get(name).context("missing package")?;
    let artifact = package.artifacts.get(key).context("missing artifact")?;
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
        darwin_arm64: Some(Download {
            url: mac.url.clone(),
            integrity: format!("sha256:{}", mac.sha256),
        }),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    Pin,
    Baseline,
    Vendor,
}

pub(super) fn client() -> Result<Client> {
    let mut builder = orbit_http::hardened_client(Duration::from_secs(5), Duration::from_secs(10))
        .user_agent("orbit-provider-releases")
        .timeout(Duration::from_secs(20));
    // Feature Instances reach public HTTPS only through their egress proxy.
    if let Ok(proxy) = env::var("HTTPS_PROXY") {
        builder = builder.proxy(reqwest::Proxy::https(proxy).context("invalid HTTPS proxy")?);
    }
    builder.build().context("cannot create HTTP client")
}

pub(super) async fn fetch(client: &Client, url: &str) -> Result<Vec<u8>> {
    let response = client
        .get(url)
        .send()
        .await
        .context("metadata request failed")?;
    ensure!(
        response.status() == 200,
        "metadata HTTP {}",
        response.status().as_u16()
    );
    orbit_http::read_bounded_bytes(response, 1024 * 1024)
        .await
        .context("invalid or oversized metadata")
}

fn json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).context("invalid or incomplete metadata")
}

fn codex(bytes: &[u8]) -> Result<Release> {
    let release: GitHubRelease = json(bytes)?;
    ensure!(
        !release.draft && !release.prerelease,
        "unpublished or prerelease"
    );
    let version = release
        .tag_name
        .strip_prefix(CODEX_TAG)
        .context("unexpected Codex tag")?
        .parse()
        .context("invalid Codex version")?;
    let asset = |name| -> Result<Release> {
        ensure!(
            release.assets.iter().filter(|a| a.name == name).count() == 1,
            "missing or duplicate asset"
        );
        let (url, digest) = release.asset(CODEX_REPO, &version, name)?;
        Ok(Release {
            version: version.clone(),
            url,
            integrity: format!("sha256:{digest}"),
            darwin_arm64: None,
        })
    };
    asset(CODEX_LINUX)
        .context("invalid Codex Linux asset or digest")?
        .pair(asset(CODEX_DARWIN).context("invalid Codex Darwin asset or digest")?)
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
        darwin_arm64: None,
    })
}
