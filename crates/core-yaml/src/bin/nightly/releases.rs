//! Release lookup for independently upgradeable Linux runtime downloads.

use std::{collections::BTreeMap, process::Command};

use anyhow::{Context, Result, ensure};
use orbit_core_yaml::{Artifact, Package, github::Release as GitHubRelease};
use semver::Version;
use serde::Deserialize;

use super::github::output;

/// A Core YAML key and the corresponding upstream filename for a version.
type AssetSpec = (&'static str, fn(&Version) -> String);

/// All architecture pins for one release, updated together.
type ReleasePins = (Version, Vec<(&'static str, Artifact)>);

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
    assets: &[AssetSpec],
) -> Result<Option<ReleasePins>> {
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
    select_release(releases, repository, prefix, current, assets)
}

/// The newest allowed release among `releases` whose tag is `prefix` plus a version, and each
/// requested asset's pin. Every asset must download from `repository` itself, under that release's tag.
fn select_release(
    releases: Vec<GitHubRelease>,
    repository: &str,
    prefix: &str,
    current: &Version,
    assets: &[AssetSpec],
) -> Result<Option<ReleasePins>> {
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
    let mut pins = Vec::with_capacity(assets.len());
    for &(key, asset_name) in assets {
        let name = asset_name(&version);
        let (url, digest) = release.asset(repository, &version, &name)?;
        pins.push((key, download_pin(url, &digest)?));
    }
    Ok(Some((version, pins)))
}

fn node_release(current: &Version) -> Result<Option<ReleasePins>> {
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
    let checksums = fetch(&format!("{base}/SHASUMS256.txt"))?;
    let pin = |file: String, label: &str| -> Result<Artifact> {
        let checksum = checksums
            .lines()
            .find(|line| line.split_whitespace().nth(1) == Some(file.as_str()))
            .with_context(|| format!("Node.js release has no checksum for the {label} build"))?;
        download_pin(format!("{base}/{file}"), checksum)
    };
    let x64 = pin(format!("node-v{version}-linux-x64.tar.xz"), "Linux x64")?;
    let arm64 = pin(format!("node-v{version}-linux-arm64.tar.xz"), "Linux arm64")?;
    Ok(Some((
        version,
        vec![("NODE", x64), ("NODE_LINUX_ARM64", arm64)],
    )))
}

fn composer_release(current: &Version) -> Result<Option<ReleasePins>> {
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
    Ok(Some((
        version,
        vec![("COMPOSER", download_pin(url, &checksum)?)],
    )))
}

pub(super) fn newer(name: &str, pin: &Package) -> Result<Option<Package>> {
    let Some(current) = &pin.version else {
        return Ok(None);
    };
    let current = Version::parse(current).with_context(|| format!("invalid {name} release pin"))?;
    // PHP is built by the static-PHP pipeline. Incus stable is pinned manually
    // from verified, mirrored Zabbly packages. pnpm is part of the vp release.
    // WireGuard and the agent are node-managed. The Hub's promoted release manifest
    // pins the Linux Conn Server.
    let result = match name {
        "caddy" => github_release(
            "caddyserver/caddy",
            "v",
            &current,
            &[
                ("CADDY_DEB", |version| {
                    format!("caddy_{version}_linux_amd64.deb")
                }),
                ("CADDY_DEB_LINUX_ARM64", |version| {
                    format!("caddy_{version}_linux_arm64.deb")
                }),
            ],
        )?,
        "node" => node_release(&current)?,
        "composer" => composer_release(&current)?,
        "vp" => github_release(
            "voidzero-dev/vite-plus",
            "v",
            &current,
            &[
                ("VP_CLI", |_| "vp-x86_64-unknown-linux-gnu.tar.gz".into()),
                ("VP_CLI_LINUX_ARM64", |_| {
                    "vp-aarch64-unknown-linux-gnu.tar.gz".into()
                }),
            ],
        )?,
        "mailpit" => github_release(
            "axllent/mailpit",
            "v",
            &current,
            &[
                ("MAILPIT_TARBALL", |_| "mailpit-linux-amd64.tar.gz".into()),
                ("MAILPIT_TARBALL_LINUX_ARM64", |_| {
                    "mailpit-linux-arm64.tar.gz".into()
                }),
            ],
        )?,
        _ => return Ok(None),
    };
    let Some((version, artifacts)) = result else {
        return Ok(None);
    };
    let mut updated = pin.clone();
    ensure!(
        updated.artifacts.len() == artifacts.len(),
        "{name} must pin exactly {} released artifact(s)",
        artifacts.len()
    );
    for (key, artifact) in artifacts {
        let slot = updated
            .artifacts
            .get_mut(key)
            .with_context(|| format!("missing pin artifact {key}"))?;
        *slot = artifact;
    }
    updated.version = Some(version.to_string());
    Ok(Some(updated))
}

#[cfg(test)]
mod tests {
    use orbit_core_yaml::{Recipe, SOURCE};
    use semver::Version;

    use super::{GitHubRelease, select_release};

    /// A repository that publishes several products, each under its own tag prefix.
    const REPOSITORY: &str = "example/monorepo";
    const PREFIX: &str = "tool-v";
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

    fn asset(version: &Version) -> String {
        format!("tool-{version}-linux-x64.tar.gz")
    }

    fn pick(
        releases: Vec<GitHubRelease>,
        current: &str,
    ) -> anyhow::Result<Option<(Version, String)>> {
        select_release(
            releases,
            REPOSITORY,
            PREFIX,
            &Version::parse(current).unwrap(),
            &[("TOOL", asset)],
        )
        .map(|found| found.map(|(version, mut artifacts)| (version, artifacts.remove(0).1.url)))
    }

    #[test]
    fn a_release_is_chosen_by_its_tag_prefix_among_the_repositorys_other_releases() {
        let repo = REPOSITORY;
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
                    "tool-0.7.9-linux-x64.tar.gz",
                ),
                release(
                    repo,
                    "tool-v0.7.9",
                    State::Draft,
                    "tool-0.7.9-linux-x64.tar.gz",
                ),
                release(
                    repo,
                    "tool-v0.7.8-rc.1",
                    State::Prerelease,
                    "tool-0.7.8-rc.1-linux-x64.tar.gz",
                ),
                release(
                    repo,
                    "tool-v0.8.0",
                    State::Published,
                    "tool-0.8.0-linux-x64.tar.gz",
                ),
                release(
                    repo,
                    "tool-v0.7.5",
                    State::Published,
                    "tool-0.7.5-linux-x64.tar.gz",
                ),
                release(
                    repo,
                    "tool-v0.7.4",
                    State::Published,
                    "tool-0.7.4-linux-x64.tar.gz",
                ),
            ],
            "0.7.3",
        )
        .unwrap();
        assert_eq!(
            found,
            Some((
                Version::new(0, 7, 5),
                "https://github.com/example/monorepo/releases/download/tool-v0.7.5/tool-0.7.5-linux-x64.tar.gz".into()
            ))
        );
        assert_eq!(
            pick(
                vec![release(
                    repo,
                    "tool-v0.7.3",
                    State::Published,
                    "tool-0.7.3-linux-x64.tar.gz"
                )],
                "0.7.3"
            )
            .unwrap(),
            None
        );
        assert_eq!(pick(vec![], "0.7.3").unwrap(), None);
    }

    #[test]
    fn an_asset_served_from_another_repository_or_tag_is_refused() {
        let error = pick(
            vec![release(
                "someone/else",
                "tool-v0.7.5",
                State::Published,
                "tool-0.7.5-linux-x64.tar.gz",
            )],
            "0.7.3",
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains(
                "expected https://github.com/example/monorepo/releases/download/tool-v0.7.5/"
            ),
            "{error}"
        );
        let mut moved = release(
            REPOSITORY,
            "tool-v0.7.5",
            State::Published,
            "tool-0.7.5-linux-x64.tar.gz",
        );
        moved.assets[0].browser_download_url = moved.assets[0]
            .browser_download_url
            .replace("tool-v0.7.5/", "tool-v0.7.4/");
        assert!(pick(vec![moved], "0.7.3").is_err());
    }

    #[test]
    fn a_release_missing_the_arm_archive_cannot_update_just_x64() {
        let version = Version::new(0, 7, 5);
        let x64 = release(
            REPOSITORY,
            "tool-v0.7.5",
            State::Published,
            &asset(&version),
        );
        let error = select_release(
            vec![x64],
            REPOSITORY,
            PREFIX,
            &Version::new(0, 7, 3),
            &[
                ("TOOL", asset),
                ("TOOL_LINUX_ARM64", |v| {
                    format!("tool-{v}-linux-arm64.tar.gz")
                }),
            ],
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("missing tool-0.7.5-linux-arm64.tar.gz")
        );
    }

    #[test]
    fn nightly_accepts_the_incus_semver_pin_without_proposing_an_update() {
        let recipe = Recipe::parse(SOURCE).unwrap();
        assert!(
            super::newer("incus", &recipe.packages["incus"])
                .unwrap()
                .is_none()
        );
    }

    /// The Linux Conn Server comes only from the Hub's promoted release manifest: Core YAML pins no Conn Server, so
    /// the nightly check never proposes one.
    #[test]
    fn core_yaml_pins_no_conn_server() {
        let recipe = Recipe::parse(SOURCE).unwrap();
        assert!(!recipe.packages.contains_key("conn-server"));
        assert!(
            recipe
                .packages
                .values()
                .flat_map(|package| package.artifacts.keys())
                .all(|identifier| identifier != "CONN_SERVER")
        );
    }
}
