//! The provider CLI versions the Hub approves for every machine, and what each machine reports back.
//!
//! The Hub holds one [`ApprovedSet`]: a version, a download URL and a SHA-256 per platform for each of the four agent
//! CLIs Conn Server drives. `node.converge`, `node.role_add` and the Mac template refresh carry it, and an Agent installs
//! and activates exactly those releases. It never chooses a CLI from the recipe it was built with. An Agent that has
//! not received a set yet keeps the CLIs it has.
//!
//! An order names only the four known CLIs ([`CLIS`]), each downloaded from its vendor's host
//! ([`ApprovedSet::validate`]). The Agent checks every download against its digest before unpacking it.
//!
//! Each machine reports a [`Report`] in its node state: the digest of the set it holds, the version each CLI's active
//! executable belongs to, and the code of a failed activation.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// The agent CLIs, by the name orders and reports use.
pub const CLIS: [&str; 4] = ["claude", "codex", "agy", "grok"];

/// Maps a Conn Server provider driver (or default built-in provider instance ID) to its managed CLI
/// name in [`CLIS`]. Custom provider instance IDs return `None` because only Conn Server knows
/// which driver they run.
#[must_use]
pub fn cli_for_driver(driver: &str) -> Option<&'static str> {
    match driver {
        "claudeAgent" => Some("claude"),
        "codex" => Some("codex"),
        "antigravity" => Some("agy"),
        "grok" => Some("grok"),
        _ => None,
    }
}

/// The error code a machine reports when it could not activate the approved set.
pub const INSTALL_FAILED: &str = "conn.provider_install_failed";

/// One download and the SHA-256 of its bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub url: String,
    pub sha256: String,
}

/// One CLI release for the platforms Orbit runs CLIs on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    pub version: String,
    pub linux_x64: Artifact,
    /// Present in the full catalog and Linux ARM64 orders. Other machines keep their existing wire format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linux_arm64: Option<Artifact>,
    pub darwin_arm64: Artifact,
}

impl Release {
    /// Adding the first Linux ARM64 download leaves every previously approved binary intact.
    #[must_use]
    pub fn changes_existing_release(&self, previous: &Self) -> bool {
        self.version != previous.version
            || self.linux_x64 != previous.linux_x64
            || self.darwin_arm64 != previous.darwin_arm64
            || (previous.linux_arm64.is_some() && self.linux_arm64 != previous.linux_arm64)
    }
}

/// The provider CLI releases every machine runs. Exactly the four known CLIs: an order naming any other is refused
/// when it is read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovedSet {
    pub claude: Release,
    pub codex: Release,
    pub agy: Release,
    pub grok: Release,
}

/// The vendor host and path prefix each CLI downloads from.
fn vendor(cli: &str) -> (&'static str, &'static str) {
    match cli {
        "claude" => ("registry.npmjs.org", "/@anthropic-ai/claude-code-"),
        "codex" => ("github.com", "/openai/codex/releases/download/rust-v"),
        "agy" => (
            "storage.googleapis.com",
            "/antigravity-public/antigravity-cli/",
        ),
        _ => ("x.ai", "/cli/unified/agent-host-"),
    }
}

/// The recipe package each CLI is pinned under in Core YAML.
fn package(cli: &str) -> &'static str {
    match cli {
        "claude" => "claude-code",
        other => match other {
            "codex" => "codex",
            "agy" => "agy",
            _ => "grok",
        },
    }
}

fn valid_sha256(sha256: &str) -> bool {
    sha256.len() == 64
        && sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// An `https` URL on `cli`'s vendor host under its release path, with no port, credentials, query, fragment,
/// escape or parent segment.
fn valid_url(cli: &str, url: &str) -> bool {
    let (host, prefix) = vendor(cli);
    url.strip_prefix("https://")
        .and_then(|rest| rest.strip_prefix(host))
        .and_then(|path| path.strip_prefix(prefix))
        .is_some_and(|tail| {
            !tail.is_empty()
                && !tail.contains("..")
                && !tail.contains("//")
                && tail
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._~+-/".contains(&b))
        })
}

impl ApprovedSet {
    /// Each CLI's name with its release, in [`CLIS`] order.
    #[must_use]
    pub fn releases(&self) -> [(&'static str, &Release); 4] {
        [
            ("claude", &self.claude),
            ("codex", &self.codex),
            ("agy", &self.agy),
            ("grok", &self.grok),
        ]
    }

    /// The release of the CLI named `cli`.
    #[must_use]
    pub fn release(&self, cli: &str) -> Option<&Release> {
        self.releases()
            .into_iter()
            .find_map(|(name, release)| (name == cli).then_some(release))
    }

    /// Each CLI's approved version, by name.
    #[must_use]
    pub fn versions(&self) -> BTreeMap<String, String> {
        self.releases()
            .into_iter()
            .map(|(cli, release)| (cli.to_owned(), release.version.clone()))
            .collect()
    }

    /// The wire format shared by Linux x86-64, macOS and Mac templates. Older
    /// Agents reject extra fields, and the digest also covers the serialized field order.
    #[must_use]
    pub fn without_linux_arm64(mut self) -> Self {
        self.claude.linux_arm64 = None;
        self.codex.linux_arm64 = None;
        self.agy.linux_arm64 = None;
        self.grok.linux_arm64 = None;
        self
    }

    /// The set `recipe` pins.
    ///
    /// # Errors
    ///
    /// Names the package whose version or platform downloads are missing.
    pub fn from_recipe(recipe: &orbit_core_yaml::Recipe) -> Result<Self, String> {
        let release = |cli: &str| {
            let name = package(cli);
            let pinned = recipe
                .packages
                .get(name)
                .ok_or_else(|| format!("Core YAML pins no {name}"))?;
            let key = orbit_core_yaml::provider::linux_key(name)
                .ok_or_else(|| format!("no key for {name}"))?;
            let artifact = |id: String| {
                pinned
                    .artifacts
                    .get(&id)
                    .map(|a| Artifact {
                        url: a.url.clone(),
                        sha256: a.sha256.clone(),
                    })
                    .ok_or_else(|| format!("Core YAML pins no {id}"))
            };
            Ok::<_, String>(Release {
                version: pinned
                    .version
                    .clone()
                    .ok_or_else(|| format!("Core YAML pins no {name} version"))?,
                linux_x64: artifact(key.to_owned())?,
                linux_arm64: Some(artifact(format!("{key}_LINUX_ARM64"))?),
                darwin_arm64: artifact(format!("{key}_DARWIN_ARM64"))?,
            })
        };
        let set = Self {
            claude: release("claude")?,
            codex: release("codex")?,
            agy: release("agy")?,
            grok: release("grok")?,
        };
        set.validate()?;
        Ok(set)
    }

    /// The set the Core YAML embedded in this build pins.
    ///
    /// # Panics
    ///
    /// Never for a build whose Core YAML passed its own checks.
    #[must_use]
    pub fn core() -> Self {
        Self::from_recipe(orbit_core_yaml::recipe()).expect("Core YAML pins every provider CLI")
    }

    /// Refuses a version that is not one plain release name, a malformed digest, a download outside the CLI's vendor
    /// host, and two platforms sharing one download.
    ///
    /// # Errors
    ///
    /// Names the CLI and what is wrong, never echoing the URL.
    pub fn validate(&self) -> Result<(), String> {
        for (cli, release) in self.releases() {
            if !crate::tool_pins::valid_exact_version(&release.version) {
                return Err(format!("{cli}: invalid version"));
            }
            for artifact in [&release.linux_x64, &release.darwin_arm64]
                .into_iter()
                .chain(release.linux_arm64.as_ref())
            {
                if !valid_sha256(&artifact.sha256) {
                    return Err(format!("{cli}: sha256 must be 64 lowercase hex characters"));
                }
                if !valid_url(cli, &artifact.url) {
                    return Err(format!("{cli}: download must come from the vendor host"));
                }
            }
            if release.linux_x64.sha256 == release.darwin_arm64.sha256
                || release.linux_arm64.as_ref().is_some_and(|arm64| {
                    arm64.sha256 == release.linux_x64.sha256
                        || arm64.sha256 == release.darwin_arm64.sha256
                })
            {
                return Err(format!("{cli}: each platform needs its own download"));
            }
        }
        Ok(())
    }

    /// 64 hex characters of the SHA-256 of the set's canonical JSON.
    #[must_use]
    pub fn digest(&self) -> String {
        let bytes = serde_json::to_vec(self).expect("an approved set serializes");
        format!("{:x}", Sha256::digest(bytes))
    }
}

/// Whether a machine's own Conn Server uses the managed CLIs. A busy one keeps its earlier environment until it is idle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostUse {
    /// It runs with the managed CLIs first on its path and has read their versions.
    Managed,
    /// It may still run other executables, or could not be checked.
    Pending,
}

/// What one machine reports about its provider CLIs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// The [`ApprovedSet::digest`] of the set the machine holds. `None` until a Hub has sent one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved: Option<String>,
    /// That set itself. A Hub that never recorded what it approves reads its baseline from here. `None` from an Agent
    /// that only reports the digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<Box<ApprovedSet>>,
    /// The version each CLI's active executable belongs to, by CLI name. A CLI without an active release has no entry,
    /// and none has one while a machine that holds a set has [`HostUse::Pending`] in [`Self::host`]: it cannot say that
    /// its Conn Server runs that set. Without a set this names what an earlier build installed.
    #[serde(default)]
    pub active: BTreeMap<String, String>,
    /// The error code of the last failed attempt to activate the held set, until it is activated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
    /// The machine's own Conn Server, installed anywhere and in any user or system service. `None` without one: only
    /// Instances run the CLIs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<HostUse>,
}

/// How one machine's CLIs compare with the approved set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rollout {
    /// The machine holds the approved set and runs every approved version, its own Conn Server included.
    Current,
    /// The machine has not received or not yet activated the approved set, or its Conn Server does not use it yet.
    Pending,
    /// The machine's last attempt to activate the approved set failed.
    Failed,
}

impl Report {
    /// Whether an Instance on this machine starts its agents on `approved`: the machine activated the set for its
    /// Instances. Its own Conn Server may still wait for its threads to end, which holds up no Instance.
    #[must_use]
    pub fn serves(&self, approved: &ApprovedSet) -> bool {
        self.approved.as_deref() == Some(approved.digest().as_str())
            && self.failed.is_none()
            && (self.host == Some(HostUse::Pending) || self.active == approved.versions())
    }

    /// Whether this report proves the machine holds the approved release of `cli` (or the whole
    /// `approved` set when `cli` is `None`, as for a custom provider instance whose driver only
    /// Conn Server knows).
    #[must_use]
    pub fn holds_approved(&self, approved: &ApprovedSet, cli: Option<&str>) -> bool {
        let Some(reported) = self.approved.as_deref() else {
            return false;
        };
        if let Some(held) = self.held.as_deref() {
            if reported != held.digest() {
                return false;
            }
            if reported == approved.digest() {
                return true;
            }
            return cli.is_some_and(|cli| {
                approved
                    .release(cli)
                    .is_some_and(|want| held.release(cli) == Some(want))
            });
        }
        reported == approved.digest()
    }

    /// Compares the report with `approved`. A failure counts only against the set the machine was asked to activate,
    /// and a machine is current only when every active version is the approved one.
    #[must_use]
    pub fn rollout(&self, approved: &ApprovedSet) -> Rollout {
        if self.approved.as_deref() != Some(approved.digest().as_str()) {
            Rollout::Pending
        } else if self.failed.is_some() {
            Rollout::Failed
        } else if self.host != Some(HostUse::Pending) && self.active == approved.versions() {
            Rollout::Current
        } else {
            Rollout::Pending
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_first_arm_download_leaves_the_existing_release_unchanged() {
        let current = synthetic().claude;
        let mut previous = current.clone();
        previous.linux_arm64 = None;
        assert!(!current.changes_existing_release(&previous));
        previous.linux_x64.sha256 = "11".repeat(32);
        assert!(current.changes_existing_release(&previous));
        previous = current.clone();
        previous.linux_arm64.as_mut().unwrap().sha256 = "22".repeat(32);
        assert!(current.changes_existing_release(&previous));
        previous = current.clone();
        previous.version = "0.9.0".into();
        assert!(current.changes_existing_release(&previous));
    }

    fn artifact(url: &str, n: u8) -> Artifact {
        Artifact {
            url: url.into(),
            sha256: format!("{n:02x}").repeat(32),
        }
    }

    pub(crate) fn synthetic() -> ApprovedSet {
        let release = |version: &str, linux: &str, linux_arm64: &str, darwin: &str, n| Release {
            version: version.into(),
            linux_x64: artifact(linux, n),
            linux_arm64: Some(artifact(linux_arm64, n + 1)),
            darwin_arm64: artifact(darwin, n + 2),
        };
        ApprovedSet {
            claude: release(
                "1.0.0",
                "https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/-/claude-code-linux-x64-1.0.0.tgz",
                "https://registry.npmjs.org/@anthropic-ai/claude-code-linux-arm64/-/claude-code-linux-arm64-1.0.0.tgz",
                "https://registry.npmjs.org/@anthropic-ai/claude-code-darwin-arm64/-/claude-code-darwin-arm64-1.0.0.tgz",
                1,
            ),
            codex: release(
                "0.1.0",
                "https://github.com/openai/codex/releases/download/rust-v0.1.0/codex-package-x86_64-unknown-linux-musl.tar.gz",
                "https://github.com/openai/codex/releases/download/rust-v0.1.0/codex-package-aarch64-unknown-linux-musl.tar.gz",
                "https://github.com/openai/codex/releases/download/rust-v0.1.0/codex-package-aarch64-apple-darwin.tar.gz",
                4,
            ),
            agy: release(
                "1.0.0",
                "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.0.0-1/linux-x64/cli_linux_x64.tar.gz",
                "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.0.0-1/linux-arm/cli_linux_arm64.tar.gz",
                "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.0.0-1/darwin-arm/cli_mac_arm64.tar.gz",
                7,
            ),
            grok: release(
                "1.0.0",
                "https://x.ai/cli/unified/agent-host-1.0.0-linux-x86_64",
                "https://x.ai/cli/unified/agent-host-1.0.0-linux-aarch64",
                "https://x.ai/cli/unified/agent-host-1.0.0-macos-aarch64",
                10,
            ),
        }
    }

    #[test]
    fn legacy_two_platform_json_still_deserializes_and_validates() {
        let mut legacy = serde_json::to_value(synthetic()).unwrap();
        for cli in CLIS {
            legacy[cli].as_object_mut().unwrap().remove("linux_arm64");
        }
        let parsed: ApprovedSet = serde_json::from_value(legacy).unwrap();
        parsed.validate().unwrap();
        assert!(parsed.claude.linux_arm64.is_none());
    }

    #[test]
    fn the_core_set_is_the_recipe_and_valid() {
        let set = ApprovedSet::core();
        set.validate().unwrap();
        let recipe = orbit_core_yaml::recipe();
        assert_eq!(
            Some(&set.claude.version),
            recipe.packages["claude-code"].version.as_ref()
        );
        assert_eq!(
            set.grok.darwin_arm64.sha256,
            recipe.packages["grok"].artifacts["GROK_DARWIN_ARM64"].sha256
        );
        assert_eq!(
            set.grok.linux_arm64.as_ref().unwrap().sha256,
            recipe.packages["grok"].artifacts["GROK_LINUX_ARM64"].sha256
        );
        assert_eq!(set.digest(), ApprovedSet::core().digest());
        // Approving a model, its price or an AI Router release moves no machine to another set.
        let mut audited = recipe.clone();
        audited.approved.ai_router.version = "0.0.1".into();
        audited.approved.models.clear();
        audited.approved.model_prices.clear();
        // Neither does a build that changed other packages only.
        audited.packages.get_mut("caddy").unwrap().version = Some("99.0.0".into());
        assert_eq!(ApprovedSet::from_recipe(&audited), Ok(set));
    }

    #[test]
    fn existing_agents_keep_the_same_strict_release_shape_and_digest() {
        #[derive(Serialize, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct ExistingRelease {
            version: String,
            linux_x64: Artifact,
            darwin_arm64: Artifact,
        }
        #[derive(Serialize, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct ExistingSet {
            claude: ExistingRelease,
            codex: ExistingRelease,
            agy: ExistingRelease,
            grok: ExistingRelease,
        }
        let full = ApprovedSet::core();
        let wire = full.clone().without_linux_arm64();
        let old: ExistingSet =
            serde_json::from_value(serde_json::to_value(&wire).unwrap()).unwrap();
        let bytes = serde_json::to_vec(&old).unwrap();
        assert_eq!(wire.digest(), format!("{:x}", Sha256::digest(bytes)));
        assert_ne!(wire.digest(), full.digest());
        assert_eq!(wire.versions(), full.versions());
    }

    #[test]
    fn orders_name_only_known_clis_from_their_vendor_hosts() {
        synthetic().validate().unwrap();
        let mut extra = serde_json::to_value(synthetic()).unwrap();
        extra["gemini"] = extra["claude"].clone();
        assert!(serde_json::from_value::<ApprovedSet>(extra).is_err());
        let mut missing = serde_json::to_value(synthetic()).unwrap();
        missing.as_object_mut().unwrap().remove("grok");
        assert!(serde_json::from_value::<ApprovedSet>(missing).is_err());

        let foreign = [
            "https://evil.example/@anthropic-ai/claude-code-linux-x64/-/x.tgz",
            "http://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/-/x.tgz",
            "https://registry.npmjs.org.evil.example/@anthropic-ai/claude-code-x.tgz",
            "https://registry.npmjs.org:8443/@anthropic-ai/claude-code-x.tgz",
            "https://registry.npmjs.org@evil.example/@anthropic-ai/claude-code-x.tgz",
            "https://registry.npmjs.org/@anthropic-ai/claude-code-x/../../evil.tgz",
            "https://registry.npmjs.org/@anthropic-ai/claude-code-x.tgz?redirect=evil",
            "https://registry.npmjs.org/@other/claude-code-x.tgz",
            "https://github.com/openai/codex/releases/download/rust-v1/codex.tgz",
        ];
        for url in foreign {
            let mut set = synthetic();
            set.claude.linux_x64.url = url.into();
            let error = set.validate().unwrap_err();
            assert!(
                error.starts_with("claude:") && !error.contains(url),
                "{url}"
            );
        }
    }

    #[test]
    fn malformed_versions_and_digests_are_refused() {
        for version in ["", "../1.0.0", "1.0.0/x", "latest@next", "1 0"] {
            let mut set = synthetic();
            set.codex.version = version.into();
            assert!(set.validate().is_err(), "{version}");
        }
        for sha256 in ["ab".repeat(31), "AB".repeat(32), "zz".repeat(32)] {
            let mut set = synthetic();
            set.agy.darwin_arm64.sha256 = sha256.clone();
            assert!(set.validate().is_err(), "{sha256}");
        }
        let mut shared = synthetic();
        shared.grok.darwin_arm64.sha256 = shared.grok.linux_x64.sha256.clone();
        assert!(shared.validate().is_err());
        let mut shared_arm64 = synthetic();
        shared_arm64.grok.linux_arm64.as_mut().unwrap().sha256 =
            shared_arm64.grok.linux_x64.sha256.clone();
        assert!(shared_arm64.validate().is_err());
    }

    #[test]
    fn a_machine_is_current_only_on_the_approved_versions() {
        let approved = synthetic();
        let mut report = Report {
            approved: Some(approved.digest()),
            held: None,
            active: approved.versions(),
            failed: None,
            host: None,
        };
        assert_eq!(report.rollout(&approved), Rollout::Current);
        report.host = Some(HostUse::Pending);
        assert_eq!(report.rollout(&approved), Rollout::Pending);
        // A busy Conn Server of the machine's own delays no Instance. A failed activation does.
        assert!(report.serves(&approved));
        report.failed = Some(INSTALL_FAILED.into());
        assert!(!report.serves(&approved));
        report.failed = None;
        report.host = Some(HostUse::Managed);
        assert_eq!(report.rollout(&approved), Rollout::Current);
        report.active.insert("claude".into(), "0.9.0".into());
        assert_eq!(report.rollout(&approved), Rollout::Pending);
        assert!(!report.serves(&approved));
        report.failed = Some(INSTALL_FAILED.into());
        assert_eq!(report.rollout(&approved), Rollout::Failed);
        // A failure against an earlier set says nothing about this one.
        report.approved = Some(synthetic_other().digest());
        assert_eq!(report.rollout(&approved), Rollout::Pending);
        assert_eq!(Report::default().rollout(&approved), Rollout::Pending);
    }

    fn synthetic_other() -> ApprovedSet {
        let mut set = synthetic();
        set.claude.version = "0.9.0".into();
        set
    }

    #[test]
    fn holds_approved_scopes_to_the_requested_cli_when_held_set_is_reported() {
        assert_eq!(cli_for_driver("claudeAgent"), Some("claude"));
        assert_eq!(cli_for_driver("codex"), Some("codex"));
        assert_eq!(cli_for_driver("antigravity"), Some("agy"));
        assert_eq!(cli_for_driver("grok"), Some("grok"));
        assert_eq!(cli_for_driver("codex-work"), None);

        let approved = synthetic();
        let other = synthetic_other(); // differs only in `claude`
        let report = Report {
            approved: Some(other.digest()),
            held: Some(Box::new(other.clone())),
            active: other.versions(),
            failed: None,
            host: None,
        };
        // Unchanged CLIs pass; changed CLI and unknown/custom instances wait.
        assert!(report.holds_approved(&approved, Some("codex")));
        assert!(report.holds_approved(&approved, Some("agy")));
        assert!(report.holds_approved(&approved, Some("grok")));
        assert!(!report.holds_approved(&approved, Some("claude")));
        assert!(!report.holds_approved(&approved, None));
        assert!(!report.holds_approved(&approved, Some("bogus")));

        // An older digest-only agent (`held: None`) matches only when the full digest matches.
        let digest_only = Report {
            held: None,
            ..report.clone()
        };
        assert!(!digest_only.holds_approved(&approved, Some("codex")));
        let matching_digest_only = Report {
            approved: Some(approved.digest()),
            held: None,
            active: approved.versions(),
            failed: None,
            host: None,
        };
        assert!(matching_digest_only.holds_approved(&approved, Some("codex")));
        assert!(matching_digest_only.holds_approved(&approved, None));

        // A mismatched or missing digest fails closed in both directions and never trusts `held`.
        let mismatched_approved = Report {
            approved: Some(approved.digest()),
            held: Some(Box::new(other.clone())),
            active: approved.versions(),
            failed: None,
            host: None,
        };
        assert!(!mismatched_approved.holds_approved(&approved, Some("claude")));
        assert!(!mismatched_approved.holds_approved(&approved, Some("codex")));
        assert!(!mismatched_approved.holds_approved(&approved, None));
        let mismatched_held = Report {
            approved: Some(other.digest()),
            held: Some(Box::new(approved.clone())),
            active: approved.versions(),
            failed: None,
            host: None,
        };
        assert!(!mismatched_held.holds_approved(&approved, Some("claude")));
        assert!(!mismatched_held.holds_approved(&approved, Some("codex")));
        assert!(!mismatched_held.holds_approved(&approved, None));
        let setless = Report {
            approved: None,
            held: Some(Box::new(approved.clone())),
            active: approved.versions(),
            failed: None,
            host: None,
        };
        assert!(!setless.holds_approved(&approved, Some("codex")));
    }
}
