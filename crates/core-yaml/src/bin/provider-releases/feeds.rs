//! Metadata only. Never fetch a URL supplied by a response or a local pin.

#[path = "../nightly/asset.rs"]
mod asset;

use std::{env, fs, time::Duration};

use anyhow::{Context, Result, ensure};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use orbit_core_yaml::{Recipe, SOURCE};
use reqwest::Client;
use semver::Version;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use asset::{CODEX_ASSET, CODEX_REPO, CODEX_TAG, GitHubRelease};

const CLI: &str = "claude-code-linux-x64";
const SDK: &str = "claude-agent-sdk";
const REGISTRY: &str = "https://registry.npmjs.org/@anthropic-ai";
const GROK: &str = "https://x.ai/cli/unified";
const MANIFEST: &str = "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/linux_amd64.json";
const STORAGE: &str = "https://storage.googleapis.com/antigravity-public/antigravity-cli";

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

fn grok_file(version: &Version) -> String {
    format!("agent-host-{version}-linux-x86_64")
}

impl Provider {
    // Validate saved identities too, including before an offline rerun.
    pub(super) fn validate(self, release: &Release, source: Source) -> Result<()> {
        let Release {
            version,
            url,
            integrity,
        } = release;
        stable(version)?;
        let valid_url = match self {
            Self::Codex => {
                *url == format!(
                    "https://github.com/{CODEX_REPO}/releases/download/{CODEX_TAG}{version}/{CODEX_ASSET}"
                )
            }
            Self::ClaudeCode | Self::ClaudeAgentSdk => {
                let name = if self == Self::ClaudeCode { CLI } else { SDK };
                *url == format!("{REGISTRY}/{name}/-/{name}-{version}.tgz")
            }
            Self::GrokUnified => *url == format!("{GROK}/{}", grok_file(version)),
            Self::Antigravity => url
                .strip_prefix(&format!("{STORAGE}/{version}-"))
                .and_then(|path| path.strip_suffix("/linux-x64/cli_linux_x64.tar.gz"))
                .is_some_and(|build| {
                    !build.is_empty()
                        && build.len() <= 20
                        && build.bytes().all(|c| c.is_ascii_digit())
                }),
        };
        ensure!(valid_url, "unexpected artifact URL or target");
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
        let pin = match self {
            Self::Codex => recipe_pin("codex", "CODEX")?,
            Self::ClaudeCode => recipe_pin("claude-code", "CLAUDE_CODE")?,
            Self::GrokUnified => recipe_pin("grok", "GROK")?,
            Self::Antigravity => recipe_pin("agy", "AGY")?,
            Self::ClaudeAgentSdk => {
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
                }
            }
        };
        self.validate(&pin, Source::Pin)?;
        Ok(pin)
    }

    pub(super) async fn latest(
        self,
        fetch: impl AsyncFn(&str) -> Result<Vec<u8>>,
    ) -> Result<Release> {
        match self {
            Self::Codex => codex(
                &fetch(&format!(
                    "https://api.github.com/repos/{CODEX_REPO}/releases/latest"
                ))
                .await?,
            ),
            Self::ClaudeCode | Self::ClaudeAgentSdk => {
                let name = if self == Self::ClaudeCode { CLI } else { SDK };
                npm(name, &fetch(&format!("{REGISTRY}/{name}/latest")).await?)
            }
            Self::GrokUnified => {
                let bytes = fetch(&format!("{GROK}/latest")).await?;
                let version = std::str::from_utf8(&bytes)
                    .context("invalid Grok version")?
                    .trim()
                    .parse()
                    .context("invalid Grok version")?;
                stable(&version)?;
                let checksum = fetch(&format!("{GROK}/{}.sha256", grok_file(&version)))
                    .await
                    .context("Grok checksum request failed")?;
                grok(version, &checksum)
            }
            Self::Antigravity => antigravity(&fetch(MANIFEST).await?),
        }
    }
}

fn recipe_pin(name: &str, key: &str) -> Result<Release> {
    let recipe = Recipe::parse(SOURCE).context("invalid core.yaml")?;
    let package = recipe.packages.get(name).context("missing package")?;
    let artifact = package.artifacts.get(key).context("missing artifact")?;
    Ok(Release {
        version: package
            .version
            .as_deref()
            .context("missing version")?
            .parse()
            .context("invalid pin version")?,
        url: artifact.url.clone(),
        integrity: format!("sha256:{}", artifact.sha256),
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
    ensure!(
        release
            .assets
            .iter()
            .filter(|a| a.name == CODEX_ASSET)
            .count()
            == 1,
        "missing or duplicate Codex Linux asset"
    );
    let (url, digest) = release
        .asset(CODEX_REPO, &version, CODEX_ASSET)
        .context("invalid Codex asset or digest")?;
    Ok(Release {
        version,
        url,
        integrity: format!("sha256:{digest}"),
    })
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
    for (field, expected) in [
        (package.os, "linux"),
        (package.cpu, "x64"),
        (package.libc, "glibc"),
    ] {
        match field {
            None if name == SDK => {}
            Some(values) if values == [expected] => {}
            _ => anyhow::bail!("wrong npm platform"),
        }
    }
    Ok(Release {
        version: package.version,
        url: package.dist.tarball,
        integrity: package.dist.integrity,
    })
}

fn grok(version: Version, bytes: &[u8]) -> Result<Release> {
    let mut fields = std::str::from_utf8(bytes)
        .context("invalid checksum")?
        .split_whitespace();
    let sha256 = fields.next().context("missing checksum")?;
    let file = grok_file(&version);
    ensure!(
        fields.next() == Some(&file) && fields.next().is_none(),
        "wrong Grok checksum target"
    );
    Ok(Release {
        version,
        url: format!("{GROK}/{file}"),
        integrity: format!("sha256:{sha256}"),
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
    })
}
