//! Release lookup for independently upgradeable Linux runtime downloads.

use std::{collections::BTreeMap, process::Command};

use anyhow::{Context, Result, ensure};
use orbit_core_yaml::{Artifact, Package};
use semver::Version;
use serde::Deserialize;

use super::github::output;

/// Where new Conn Server releases are published (the release workflow
/// `.github/workflows/conn-server-release.yml` of this repository). Pins made before the move name
/// `nckrtl/conn` download URLs and keep working: a pin is a URL and a SHA-256, and only a newer
/// release found here replaces it.
pub(super) const CONN_SERVER_RELEASES: &str = "hardimpactdev/orbit";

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
    // Every page: a repository that also publishes other releases (this one) can push a
    // product's newest tag past the first hundred.
    let lines = output(
        Command::new("gh").args([
            "api",
            "--paginate",
            &format!("repos/{repository}/releases?per_page=100"),
            "--jq",
            ".[]",
        ]),
        "list upstream GitHub releases",
    )?;
    let releases = lines
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<Vec<GitHubRelease>, _>>()?;
    select_release(releases, repository, prefix, current, asset_name)
}

/// The newest allowed release among `releases` whose tag is `prefix` plus a version, and its
/// asset's pin. The asset must download from `repository` itself, under that release's tag.
fn select_release(
    releases: Vec<GitHubRelease>,
    repository: &str,
    prefix: &str,
    current: &Version,
    asset_name: impl Fn(&Version) -> String,
) -> Result<Option<(Version, Artifact)>> {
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
    let expected = format!(
        "https://github.com/{repository}/releases/download/{}/{name}",
        release.tag_name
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
        "conn-server" => {
            github_release(CONN_SERVER_RELEASES, "conn-server-v", &current, |version| {
                format!("conn-server-{version}-linux-x64.tar.gz")
            })?
        }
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

#[cfg(test)]
mod tests {
    use orbit_core_yaml::{Recipe, SOURCE};
    use semver::Version;

    use super::{CONN_SERVER_RELEASES, GitHubRelease, select_release};

    const DIGEST: &str = "sha256:9191c6445cf1c6e17b4557d176139294a154e5b076964f0933cf80ec70433d08";

    #[derive(Clone, Copy, PartialEq)]
    enum State {
        Published,
        Draft,
        Prerelease,
    }

    fn release(repository: &str, tag: &str, state: State, asset: &str) -> GitHubRelease {
        serde_json::from_value(serde_json::json!({
            "tag_name": tag,
            "draft": state == State::Draft,
            "prerelease": state == State::Prerelease,
            "assets": [{
                "name": asset,
                "browser_download_url": format!("https://github.com/{repository}/releases/download/{tag}/{asset}"),
                "digest": DIGEST,
            }],
        }))
        .unwrap()
    }

    fn conn_asset(version: &Version) -> String {
        format!("conn-server-{version}-linux-x64.tar.gz")
    }

    fn pick(
        releases: Vec<GitHubRelease>,
        current: &str,
    ) -> anyhow::Result<Option<(Version, String)>> {
        select_release(
            releases,
            CONN_SERVER_RELEASES,
            "conn-server-v",
            &Version::parse(current).unwrap(),
            conn_asset,
        )
        .map(|found| found.map(|(version, artifact)| (version, artifact.url)))
    }

    #[test]
    fn conn_server_comes_from_this_repository_among_its_other_releases() {
        let repo = CONN_SERVER_RELEASES;
        let found = pick(
            vec![
                release(
                    repo,
                    "v9.0.0",
                    State::Published,
                    "orbit-agent-linux-x64.tar.gz",
                ),
                release(
                    repo,
                    "agent-v0.7.9",
                    State::Published,
                    "conn-server-0.7.9-linux-x64.tar.gz",
                ),
                release(
                    repo,
                    "conn-server-v0.7.9",
                    State::Draft,
                    "conn-server-0.7.9-linux-x64.tar.gz",
                ),
                release(
                    repo,
                    "conn-server-v0.7.8-rc.1",
                    State::Prerelease,
                    "conn-server-0.7.8-rc.1-linux-x64.tar.gz",
                ),
                release(
                    repo,
                    "conn-server-v0.8.0",
                    State::Published,
                    "conn-server-0.8.0-linux-x64.tar.gz",
                ),
                release(
                    repo,
                    "conn-server-v0.7.5",
                    State::Published,
                    "conn-server-0.7.5-linux-x64.tar.gz",
                ),
                release(
                    repo,
                    "conn-server-v0.7.4",
                    State::Published,
                    "conn-server-0.7.4-linux-x64.tar.gz",
                ),
            ],
            "0.7.3",
        )
        .unwrap();
        assert_eq!(
            found,
            Some((
                Version::new(0, 7, 5),
                "https://github.com/hardimpactdev/orbit/releases/download/conn-server-v0.7.5/conn-server-0.7.5-linux-x64.tar.gz".into()
            ))
        );
        assert_eq!(
            pick(
                vec![release(
                    repo,
                    "conn-server-v0.7.3",
                    State::Published,
                    "conn-server-0.7.3-linux-x64.tar.gz"
                )],
                "0.7.3"
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn an_asset_served_from_another_repository_or_tag_is_refused() {
        let error = pick(
            vec![release(
                "nckrtl/conn",
                "conn-server-v0.7.5",
                State::Published,
                "conn-server-0.7.5-linux-x64.tar.gz",
            )],
            "0.7.3",
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains(
                "not https://github.com/hardimpactdev/orbit/releases/download/conn-server-v0.7.5/"
            ),
            "{error}"
        );
        let mut moved = release(
            CONN_SERVER_RELEASES,
            "conn-server-v0.7.5",
            State::Published,
            "conn-server-0.7.5-linux-x64.tar.gz",
        );
        moved.assets[0].browser_download_url = moved.assets[0]
            .browser_download_url
            .replace("conn-server-v0.7.5/", "conn-server-v0.7.4/");
        assert!(pick(vec![moved], "0.7.3").is_err());
    }

    /// The pin made before the move keeps its nckrtl/conn URL until a newer release replaces it.
    #[test]
    fn the_current_pin_keeps_its_url_until_an_upgrade() {
        let recipe = Recipe::parse(SOURCE).unwrap();
        let pin = &recipe.packages["conn-server"];
        let artifact = &pin.artifacts["CONN_SERVER"];
        let version = pin.version.as_deref().unwrap();
        assert!(
            artifact
                .url
                .starts_with("https://github.com/nckrtl/conn/releases/download/conn-server-v")
                || artifact.url.starts_with(
                    "https://github.com/hardimpactdev/orbit/releases/download/conn-server-v"
                ),
            "{}",
            artifact.url
        );
        assert!(
            artifact.url.ends_with(&format!(
                "/conn-server-v{version}/conn-server-{version}-linux-x64.tar.gz"
            )),
            "{}",
            artifact.url
        );
        assert_eq!(pick(vec![], version).unwrap(), None);
    }
}
