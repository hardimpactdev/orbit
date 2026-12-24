//! What a merged provider audit approved for the rollout to release: the AI Router and
//! one model per family. No machine installs or applies these entries.

use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::minor_of;

/// The curated model families of each AI Router provider, in display order.
pub const FAMILIES: &[(&str, &[&str])] = &[
    ("claude", &["fable", "opus", "sonnet", "haiku"]),
    ("codex", &["astra", "sol", "terra", "luna"]),
    ("antigravity", &["neon", "carbon", "helium"]),
    ("grok", &["grok"]),
];

/// The AI Router release the GitHub repository publishes for Linux amd64.
pub const AI_ROUTER_REPOSITORY: &str = "router-for-me/CLIProxyAPI";

/// The approved AI Router (`CLIProxyAPI`) release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Router {
    /// The release version, such as `8.1.36`.
    pub version: String,
    /// The Linux amd64 release archive.
    pub url: String,
    /// SHA-256 of the archive, as published in the release's `checksums.txt`.
    pub sha256: String,
}

/// Everything a merged provider audit approved beyond the machine pins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Approved {
    /// The approved AI Router release.
    pub ai_router: Router,
    /// The approved model ID per family, by provider and family.
    pub models: BTreeMap<String, BTreeMap<String, String>>,
}

/// The exact archive URL of AI Router `version`.
#[must_use]
pub fn ai_router_url(version: &str) -> String {
    format!(
        "https://github.com/{AI_ROUTER_REPOSITORY}/releases/download/v{version}/CLIProxyAPI_{version}_linux_amd64.tar.gz"
    )
}

/// The families of `provider`, when it is an AI Router provider.
#[must_use]
pub fn families(provider: &str) -> Option<&'static [&'static str]> {
    FAMILIES
        .iter()
        .find_map(|&(name, families)| (name == provider).then_some(families))
}

/// Whether `id` has the native ID shape of `provider`'s `family`.
fn belongs(provider: &str, family: &str, id: &str) -> bool {
    let release = |rest: &str| {
        !rest.is_empty()
            && rest.split(['.', '-']).all(|part| {
                !part.is_empty() && part.len() <= 3 && part.bytes().all(|b| b.is_ascii_digit())
            })
    };
    match provider {
        "claude" => id
            .strip_prefix(&format!("claude-{family}-"))
            .is_some_and(release),
        "codex" => id
            .strip_prefix("gpt-")
            .and_then(|rest| rest.strip_suffix(&format!("-{family}")))
            .is_some_and(release),
        "antigravity" => id.strip_prefix("gemini-").is_some_and(|rest| {
            rest == family
                || rest
                    .strip_suffix(&format!("-{family}"))
                    .is_some_and(release)
        }),
        "grok" => id.strip_prefix("grok-").is_some_and(release),
        _ => false,
    }
}

impl Approved {
    pub(crate) fn validate(&self) -> Result<()> {
        let router = &self.ai_router;
        ensure!(
            minor_of(&router.version).is_some()
                && router
                    .version
                    .split('.')
                    .all(|part| part == "0" || !part.starts_with('0')),
            "approved.ai-router.version must be a <major>.<minor>.<patch> release"
        );
        ensure!(
            router.url == ai_router_url(&router.version),
            "approved.ai-router.url must be {}",
            ai_router_url(&router.version)
        );
        ensure!(
            router.sha256.len() == 64
                && router
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "approved.ai-router.sha256 must be a lowercase SHA-256 digest"
        );
        for (provider, models) in &self.models {
            let known = families(provider)
                .with_context(|| format!("approved.models.{provider} is no AI Router provider"))?;
            ensure!(
                !models.is_empty(),
                "approved.models.{provider} approves no model"
            );
            for (family, id) in models {
                ensure!(
                    known.contains(&family.as_str()),
                    "approved.models.{provider}.{family} is no {provider} family"
                );
                ensure!(
                    belongs(provider, family, id),
                    "approved.models.{provider}.{family} must be a {provider} {family} model ID"
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{FAMILIES, ai_router_url};
    use crate::{Recipe, SOURCE};

    fn refused(from: &str, to: &str) -> String {
        assert!(SOURCE.contains(from), "{from}");
        format!(
            "{:#}",
            Recipe::parse(&SOURCE.replacen(from, to, 1)).unwrap_err()
        )
    }

    #[test]
    fn records_the_production_router_and_one_model_per_family() {
        let approved = &Recipe::parse(SOURCE).unwrap().approved;
        assert_eq!(approved.ai_router.version, "8.1.36");
        assert_eq!(approved.ai_router.url, ai_router_url("8.1.36"));
        assert_eq!(
            approved.ai_router.sha256,
            "def5fbd8a5f95e25430ec98f886ee792751cddce994f7469bd7587c963713632"
        );
        assert_eq!(approved.models["claude"]["opus"], "claude-opus-5-6");
        for (provider, models) in &approved.models {
            let (_, known) = FAMILIES.iter().find(|(p, _)| p == provider).unwrap();
            assert!(models.keys().all(|family| known.contains(&family.as_str())));
        }
    }

    #[test]
    fn refuses_an_unknown_family_or_provider() {
        let error = refused("opus: claude-opus-5-6", "opera: claude-opera-5-6");
        assert!(
            error.contains("approved.models.claude.opera is no claude family"),
            "{error}"
        );
        let error = refused("    claude:\n", "    anthropic:\n");
        assert!(
            error.contains("approved.models.anthropic is no AI Router provider"),
            "{error}"
        );
    }

    #[test]
    fn refuses_a_model_of_another_provider_or_family() {
        for model in [
            "gpt-6.3-astra",
            "claude-sonnet-5-6",
            "claude-opus-5-6-high",
            "claude-opus-latest",
            "claude-opus-5-6\n",
        ] {
            let error = refused("opus: claude-opus-5-6", &format!("opus: {model:?}"));
            assert!(
                error.contains("approved.models.claude.opus must be a claude opus model ID"),
                "{model}: {error}"
            );
        }
        let error = refused("grok: grok-4.7", "grok: gemini-4-neon");
        assert!(error.contains("must be a grok grok model ID"), "{error}");
    }

    #[test]
    fn refuses_a_missing_or_malformed_router_digest() {
        let digest =
            "    sha256: def5fbd8a5f95e25430ec98f886ee792751cddce994f7469bd7587c963713632\n";
        let error = refused(digest, "");
        assert!(error.contains("missing field `sha256`"), "{error}");
        for bad in [
            String::new(),
            "def5".into(),
            "A".repeat(64),
            "0".repeat(63),
            "g".repeat(64),
        ] {
            let error = refused(digest, &format!("    sha256: {bad:?}\n"));
            assert!(error.contains("lowercase SHA-256"), "{bad}: {error}");
        }
    }

    #[test]
    fn refuses_a_router_url_that_is_not_the_versions_release_archive() {
        let url = ai_router_url("8.1.36");
        for bad in [
            url.replace("8.1.36_linux_amd64", "8.1.35_linux_amd64"),
            url.replace("linux_amd64", "linux_amd64_no-plugin"),
            url.replace("router-for-me", "someone-else"),
            url.replace("https://", "http://"),
        ] {
            let error = refused(&url, &bad);
            assert!(error.contains("approved.ai-router.url must be"), "{error}");
        }
        let error = refused("version: \"8.1.36\"", "version: \"8.1\"");
        assert!(error.contains("approved.ai-router.version"), "{error}");
    }
}
