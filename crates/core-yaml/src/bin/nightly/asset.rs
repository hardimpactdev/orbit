//! GitHub asset identity shared by nightly pin selection and manual observation.

use anyhow::{Context, Result, ensure};
use semver::Version;
use serde::Deserialize;

pub(super) const CODEX_REPO: &str = "openai/codex";
pub(super) const CODEX_TAG: &str = "rust-v";
pub(super) const CODEX_ASSET: &str = "codex-package-x86_64-unknown-linux-musl.tar.gz";

#[derive(Deserialize)]
pub(super) struct GitHubRelease {
    pub(super) tag_name: String,
    pub(super) draft: bool,
    pub(super) prerelease: bool,
    pub(super) assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
pub(super) struct GitHubAsset {
    pub(super) name: String,
    pub(super) browser_download_url: String,
    digest: Option<String>,
}

impl GitHubRelease {
    pub(super) fn asset(
        self,
        repository: &str,
        version: &Version,
        name: &str,
    ) -> Result<(String, String)> {
        let asset = self
            .assets
            .into_iter()
            .find(|asset| asset.name == name)
            .with_context(|| format!("{repository} {version} is missing {name}"))?;
        let expected = format!(
            "https://github.com/{repository}/releases/download/{}/{name}",
            self.tag_name
        );
        ensure!(
            asset.browser_download_url == expected,
            "{repository} {version} serves {name} from {}, not {expected}",
            asset.browser_download_url
        );
        let digest = asset
            .digest
            .as_deref()
            .and_then(|digest| digest.strip_prefix("sha256:"))
            .with_context(|| format!("{repository} {version} is missing the SHA-256 for {name}"))?;
        Ok((asset.browser_download_url, digest.into()))
    }
}
