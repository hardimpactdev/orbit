//! Artifact identities shared by the machine recipe and manual release discovery.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail, ensure};

use crate::{Package, Proof, Recipe, minor_of};

/// The original Linux identifier also names the prefix for the Darwin constant.
#[must_use]
pub fn linux_key(name: &str) -> Option<&'static str> {
    match name {
        "claude-code" => Some("CLAUDE_CODE"),
        "codex" => Some("CODEX"),
        "agy" => Some("AGY"),
        "grok" => Some("GROK"),
        _ => None,
    }
}

/// The version of each provider CLI that `recipe` pins, by package name. Other packages change
/// the recipe without changing these.
#[must_use]
pub fn versions(recipe: &Recipe) -> BTreeMap<String, String> {
    recipe
        .packages
        .iter()
        .filter(|(name, _)| linux_key(name).is_some())
        .filter_map(|(name, package)| Some((name.clone(), package.version.clone()?)))
        .collect()
}

/// Check the Linux identity and return the only matching Darwin URL.
/// Antigravity embeds a build number in addition to the release version.
///
/// # Errors
///
/// Rejects unknown providers and noncanonical versions, vendors or targets.
pub fn darwin_url(name: &str, version: &str, linux: &str) -> Result<String> {
    ensure!(
        minor_of(version).is_some()
            && version
                .split('.')
                .all(|part| part == "0" || !part.starts_with('0')),
        "invalid provider version"
    );
    let (expected, darwin) = match name {
        "claude-code" => {
            let url = |target| {
                let package = format!("claude-code-{target}");
                format!(
                    "https://registry.npmjs.org/@anthropic-ai/{package}/-/{package}-{version}.tgz"
                )
            };
            (url("linux-x64"), url("darwin-arm64"))
        }
        "codex" => {
            let url = |target| {
                format!(
                    "https://github.com/openai/codex/releases/download/rust-v{version}/codex-package-{target}.tar.gz"
                )
            };
            (
                url("x86_64-unknown-linux-musl"),
                url("aarch64-apple-darwin"),
            )
        }
        "agy" => {
            let base = format!(
                "https://storage.googleapis.com/antigravity-public/antigravity-cli/{version}-"
            );
            let build = linux
                .strip_prefix(&base)
                .and_then(|path| path.strip_suffix("/linux-x64/cli_linux_x64.tar.gz"))
                .filter(|build| {
                    (1..=20).contains(&build.len()) && build.bytes().all(|b| b.is_ascii_digit())
                })
                .context("unexpected Antigravity Linux URL or build")?;
            return Ok(format!("{base}{build}/darwin-arm/cli_mac_arm64.tar.gz"));
        }
        "grok" => {
            let base = format!("https://x.ai/cli/unified/agent-host-{version}");
            (
                format!("{base}-linux-x86_64"),
                format!("{base}-macos-aarch64"),
            )
        }
        _ => bail!("unknown CLI provider"),
    };
    ensure!(linux == expected, "unexpected Linux artifact URL or target");
    Ok(darwin)
}

pub(super) fn validate(name: &str, key: &str, package: &Package) -> Result<()> {
    let version = package
        .version
        .as_deref()
        .context("missing provider version")?;
    ensure!(
        package.image.is_none() && package.proofs.contains(&Proof::AgentExecution),
        "expected CLI downloads and agent-execution proof"
    );
    let linux = package
        .artifacts
        .get(key)
        .context("missing Linux x64 artifact")?;
    let darwin = package
        .artifacts
        .get(&format!("{key}_DARWIN_ARM64"))
        .context("missing Darwin arm64 artifact")?;
    ensure!(package.artifacts.len() == 2, "unexpected extra platform");
    ensure!(
        darwin.url == darwin_url(name, version, &linux.url)?,
        "unexpected Darwin artifact URL or target"
    );
    ensure!(linux.sha256 != darwin.sha256, "identical platform digests");
    for pin in [linux, darwin] {
        ensure!(
            pin.sha256.bytes().all(|b| !b.is_ascii_uppercase()),
            "expected lowercase SHA-256"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{Recipe, SOURCE};

    #[test]
    fn shipped_clis_require_exact_pairs() {
        let recipe = Recipe::parse(SOURCE).unwrap();
        for (name, key, version) in [
            ("claude-code", "CLAUDE_CODE", "2.1.355"),
            ("codex", "CODEX", "0.179.0"),
            ("agy", "AGY", "1.6.2"),
            ("grok", "GROK", "2.0.25"),
        ] {
            let package = &recipe.packages[name];
            assert_eq!(package.version.as_deref(), Some(version));
            let mac = format!("{key}_DARWIN_ARM64");
            let linux = &package.artifacts[key];
            let darwin = &package.artifacts[&mac];
            let reject = |bad: crate::Package| {
                let mut changed = recipe.clone();
                changed.packages.insert(name.into(), bad);
                assert!(
                    Recipe::parse(&serde_yaml_ng::to_string(&changed).unwrap()).is_err(),
                    "{name}"
                );
            };
            for target in [key, mac.as_str()] {
                let mut bad = package.clone();
                bad.artifacts.remove(target);
                reject(bad);
                for digest in [
                    "0".repeat(63),
                    "g".repeat(64),
                    "A".repeat(64),
                    linux.sha256.clone(),
                ] {
                    if digest == package.artifacts[target].sha256 {
                        continue;
                    }
                    let mut bad = package.clone();
                    bad.artifacts.get_mut(target).unwrap().sha256 = digest;
                    reject(bad);
                }
                for url in [
                    package.artifacts[target].url.replace(version, "9.9.9"),
                    package.artifacts[target]
                        .url
                        .replace("https://", "https://evil.invalid/"),
                    format!("{}?key=synthetic-secret", package.artifacts[target].url),
                ] {
                    let mut bad = package.clone();
                    bad.artifacts.get_mut(target).unwrap().url = url;
                    reject(bad);
                }
            }
            let mut swapped = package.clone();
            swapped.artifacts.insert(key.into(), darwin.clone());
            swapped.artifacts.insert(mac.clone(), linux.clone());
            reject(swapped);
            let mut extra = package.clone();
            extra
                .artifacts
                .insert(format!("{key}_LINUX_ARM64"), linux.clone());
            reject(extra);
            let mut mismatched = package.clone();
            mismatched.version = Some("9.9.9".into());
            reject(mismatched);
        }
    }

    #[test]
    fn antigravity_requires_the_same_build_on_both_platforms() {
        let mut recipe = Recipe::parse(SOURCE).unwrap();
        let pin = recipe
            .packages
            .get_mut("agy")
            .unwrap()
            .artifacts
            .get_mut("AGY_DARWIN_ARM64")
            .unwrap();
        pin.url = pin.url.replace("/darwin-arm/", "1/darwin-arm/");
        assert!(Recipe::parse(&serde_yaml_ng::to_string(&recipe).unwrap()).is_err());
    }
}
