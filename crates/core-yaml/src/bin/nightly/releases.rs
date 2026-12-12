//! Release lookup for independently upgradeable Linux runtime downloads.

use std::{collections::BTreeMap, process::Command};

use anyhow::{Context, Result, ensure};
use orbit_core_yaml::{Artifact, Package};
use semver::Version;
use serde::Deserialize;

use super::github::output;

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    digest: Option<String>,
}

#[derive(Deserialize)]
struct NodeRelease {
    version: String,
    lts: serde_json::Value,
}

#[derive(Deserialize)]
struct ComposerRelease {
    version: String,
    path: String,
}

fn fetch(url: &str) -> Result<String> {
    output(
        Command::new("curl").args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--max-time",
            "60",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            url,
        ]),
        "fetch upstream release metadata",
    )
}

fn download_pin(url: String, checksum: &str) -> Result<Artifact> {
    let sha256 = checksum
        .split_whitespace()
        .next()
        .context("missing SHA-256")?;
    ensure!(
        sha256.len() == 64 && sha256.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid upstream SHA-256 for {url}"
    );
    Ok(Artifact {
        url,
        sha256: sha256.to_ascii_lowercase(),
    })
}

pub(super) fn allowed_upgrade(current: &Version, version: &Version) -> bool {
    version > current
        && version.pre.is_empty()
        && version.major == current.major
        && (version.major != 0 || version.minor == current.minor)
}

fn github_release(
    repository: &str,
    prefix: &str,
    current: &Version,
    asset_name: impl Fn(&Version) -> String,
) -> Result<Option<(Version, Artifact)>> {
    let json = output(
        Command::new("gh").args(["api", &format!("repos/{repository}/releases?per_page=100")]),
        "list upstream GitHub releases",
    )?;
    let releases: Vec<GitHubRelease> = serde_json::from_str(&json)?;
    let Some((version, release)) = releases
        .into_iter()
        .filter(|release| !release.draft && !release.prerelease)
        .filter_map(|release| {
            let version = Version::parse(release.tag_name.strip_prefix(prefix)?).ok()?;
            Some((version, release))
        })
        .filter(|(version, _)| allowed_upgrade(current, version))
        .max_by(|(left, _), (right, _)| left.cmp(right))
    else {
        return Ok(None);
    };
    let name = asset_name(&version);
    let asset = release
        .assets
        .into_iter()
        .find(|asset| asset.name == name)
        .with_context(|| format!("{repository} {version} is missing {name}"))?;
    let digest = asset
        .digest
        .as_deref()
        .and_then(|digest| digest.strip_prefix("sha256:"))
        .with_context(|| format!("{repository} {version} is missing the SHA-256 for {name}"))?;
    Ok(Some((
        version,
        download_pin(asset.browser_download_url, digest)?,
    )))
}

fn node_release(current: &Version) -> Result<Option<(Version, Artifact)>> {
    let releases: Vec<NodeRelease> =
        serde_json::from_str(&fetch("https://nodejs.org/dist/index.json")?)?;
    let Some(version) = releases
        .into_iter()
        .filter(|release| release.lts.is_string())
        .filter_map(|release| Version::parse(release.version.strip_prefix('v')?).ok())
        .filter(|version| allowed_upgrade(current, version))
        .max()
    else {
        return Ok(None);
    };
    let base = format!("https://nodejs.org/dist/v{version}");
    let file = format!("node-v{version}-linux-x64.tar.xz");
    let checksums = fetch(&format!("{base}/SHASUMS256.txt"))?;
    let checksum = checksums
        .lines()
        .find(|line| line.split_whitespace().nth(1) == Some(&file))
        .context("Node.js release has no checksum for the Linux x64 build")?;
    Ok(Some((
        version,
        download_pin(format!("{base}/{file}"), checksum)?,
    )))
}

fn composer_release(current: &Version) -> Result<Option<(Version, Artifact)>> {
    let mut channels: BTreeMap<String, Vec<ComposerRelease>> =
        serde_json::from_str(&fetch("https://getcomposer.org/versions")?)?;
    let Some((version, release)) = channels
        .remove("stable")
        .context("missing Composer stable channel")?
        .into_iter()
        .filter_map(|release| Some((Version::parse(&release.version).ok()?, release)))
        .filter(|(version, _)| allowed_upgrade(current, version))
        .max_by(|(left, _), (right, _)| left.cmp(right))
    else {
        return Ok(None);
    };
    ensure!(
        release.path == format!("/download/{version}/composer.phar"),
        "unexpected Composer artifact path"
    );
    let url = format!("https://getcomposer.org{}", release.path);
    let checksum = fetch(&format!("{url}.sha256sum"))?;
    Ok(Some((version, download_pin(url, &checksum)?)))
}

pub(super) fn newer(name: &str, pin: &Package) -> Result<Option<Package>> {
    let Some(current) = &pin.version else {
        return Ok(None);
    };
    let current = Version::parse(current).with_context(|| format!("invalid {name} release pin"))?;
    // PHP is built by the static-PHP pipeline. Incus is pinned to the charter's 7.0.2
    // packages. pnpm is part of the vp release; WireGuard and the agent are node-managed.
    let result = match name {
        "caddy" => github_release("caddyserver/caddy", "v", &current, |version| {
            format!("caddy_{version}_linux_amd64.deb")
        })?,
        "node" => node_release(&current)?,
        "composer" => composer_release(&current)?,
        "vp" => github_release("voidzero-dev/vite-plus", "v", &current, |_| {
            "vp-x86_64-unknown-linux-gnu.tar.gz".into()
        })?,
        "conn-server" => github_release("nckrtl/conn", "conn-server-v", &current, |version| {
            format!("conn-server-{version}-linux-x64.tar.gz")
        })?,
        "codex" => github_release("openai/codex", "rust-v", &current, |_| {
            "codex-package-x86_64-unknown-linux-musl.tar.gz".into()
        })?,
        "mailpit" => github_release("axllent/mailpit", "v", &current, |_| {
            "mailpit-linux-amd64.tar.gz".into()
        })?,
        _ => return Ok(None),
    };
    let Some((version, artifact)) = result else {
        return Ok(None);
    };
    let mut updated = pin.clone();
    ensure!(
        updated.artifacts.len() == 1,
        "{name} must pin exactly one released artifact"
    );
    let slot = updated
        .artifacts
        .values_mut()
        .next()
        .context("missing pin artifact")?;
    *slot = artifact;
    updated.version = Some(version.to_string());
    Ok(Some(updated))
}
