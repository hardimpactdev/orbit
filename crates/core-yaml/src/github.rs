//! The identity of a GitHub release asset, shared by the nightly pin selection and the provider release feeds.

use std::fmt::Display;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

/// The fields of one GitHub release that identify its downloads.
#[derive(Debug, Deserialize)]
pub struct Release {
    /// The Git tag the release was made from.
    pub tag_name: String,
    /// Not published yet.
    pub draft: bool,
    /// Published as a prerelease.
    pub prerelease: bool,
    /// The files attached to it.
    pub assets: Vec<Asset>,
}

/// One file of a [`Release`].
#[derive(Debug, Deserialize)]
pub struct Asset {
    /// The file name.
    pub name: String,
    /// Where GitHub serves it.
    pub browser_download_url: String,
    digest: Option<String>,
}

impl Release {
    /// The download URL and SHA-256 of asset `name`.
    ///
    /// # Errors
    ///
    /// Refuses a missing asset or digest, and a URL that is not `repository`'s own download under this release's tag.
    pub fn asset(
        &self,
        repository: &str,
        version: impl Display,
        name: &str,
    ) -> Result<(String, String)> {
        let asset = self
            .assets
            .iter()
            .find(|asset| asset.name == name)
            .with_context(|| format!("{repository} {version} is missing {name}"))?;
        let expected = format!(
            "https://github.com/{repository}/releases/download/{}/{name}",
            self.tag_name
        );
        ensure!(
            asset.browser_download_url == expected,
            "unexpected asset URL for {name}, expected {expected}"
        );
        let digest = asset
            .digest
            .as_deref()
            .and_then(|digest| digest.strip_prefix("sha256:"))
            .with_context(|| format!("{repository} {version} is missing the SHA-256 for {name}"))?;
        Ok((expected, digest.into()))
    }
}
