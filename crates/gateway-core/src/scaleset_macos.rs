//! Explicit opt-in policy and private repository allowlist for native macOS GitHub Actions Scale
//! Set execution (`ci:scaleset:macos-native`) targeting the sealed `macos_native` runner on `nick`.
//!
//! Disabled by default (`ORBIT_CI_MACOS_NATIVE_ENABLED` unset/false and empty allowlist).
//! Strictly refuses public repositories (`hardimpactdev/orbit`), the Linux Sabre proof fixture
//! (`hardimpactdev/orbit-ci-sabre-proof-20261215`), non-`nick` nodes, non-`workflow_dispatch`
//! triggers, and labels outside the dedicated `orbit-ci-nick-*` namespace.

use std::collections::HashSet;

use serde::Deserialize;

/// Pinned Orbit Technician node for native macOS Scale Set workloads.
pub const MACOS_NATIVE_NODE: &str = "nick";

/// Host-wide hard cap of concurrent native macOS Scale Set jobs on `nick` across all projects
/// (independent of VM count).
pub const MACOS_NATIVE_HOST_SLOT_COUNT: usize = 2;

/// Approved existing GitHub App ID (`orbit-nckrtl`).
pub const MACOS_NATIVE_APPROVED_APP_ID: i64 = 5_011_494;

/// Approved GitHub organization login.
pub const MACOS_NATIVE_APPROVED_ORGANIZATION: &str = "hardimpactdev";

/// Approved immutable numeric GitHub organization ID for [`MACOS_NATIVE_APPROVED_ORGANIZATION`].
pub const MACOS_NATIVE_APPROVED_ORGANIZATION_ID: i64 = 217_877_383;

/// Approved existing GitHub App installation ID on [`MACOS_NATIVE_APPROVED_ORGANIZATION`].
pub const MACOS_NATIVE_APPROVED_INSTALLATION_ID: i64 = 164_772_419;

/// Required unique Scale Set name and sole runner label prefix for `nick` workloads.
pub const MACOS_NATIVE_LABEL_PREFIX: &str = "orbit-ci-nick-";

/// Sole permitted GitHub Actions trigger event for `nick` native macOS workloads.
pub const MACOS_NATIVE_EVENT: &str = "workflow_dispatch";

/// Public Orbit repository (permanently forbidden on `nick`).
pub const FORBIDDEN_PUBLIC_REPOSITORY: &str = "hardimpactdev/orbit";

/// Immutable numeric GitHub repository ID for [`FORBIDDEN_PUBLIC_REPOSITORY`].
pub const FORBIDDEN_PUBLIC_REPOSITORY_ID: i64 = 1_486_801_149;

/// Linux Sabre private proof fixture repository (permanently forbidden on `nick`).
pub const FORBIDDEN_SABRE_REPOSITORY: &str = "hardimpactdev/orbit-ci-sabre-proof-20261215";

/// Immutable numeric GitHub repository ID for [`FORBIDDEN_SABRE_REPOSITORY`].
pub const FORBIDDEN_SABRE_REPOSITORY_ID: i64 = 1_498_393_018;

/// Linux Sabre private proof Scale Set label (permanently forbidden on `nick`).
pub const FORBIDDEN_SABRE_SCALE_SET_NAME: &str = "orbit-ci-sabre-6ca419be";

/// Environment variable enabling Hub admission for `ci:scaleset:macos-native` (`true`/`1`).
pub const ENV_ENABLED: &str = "ORBIT_CI_MACOS_NATIVE_ENABLED";

/// Environment variable holding the JSON array of [`MacosNativeAllowlistEntry`] records.
pub const ENV_ALLOWLIST: &str = "ORBIT_CI_MACOS_NATIVE_ALLOWLIST";

/// One explicitly allowlisted private repository workload permitted to run on `nick`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacosNativeAllowlistEntry {
    /// Approved organization login (`hardimpactdev`).
    pub organization: String,
    /// Approved immutable numeric organization ID (`217877383`).
    pub organization_id: i64,
    /// Approved existing GitHub App installation ID (`164772419`).
    pub installation_id: i64,
    /// Private repository slug (`owner/name`). Never public `orbit` or Sabre fixture.
    pub repository: String,
    /// Immutable positive numeric GitHub repository ID.
    pub repository_id: i64,
    /// Unique Scale Set name and sole runner label starting with `orbit-ci-nick-`.
    pub scale_set_name: String,
    /// Pinned workflow path under `.github/workflows/*.yml` or `.yaml`.
    pub workflow_path: String,
    /// Pinned full git ref (`refs/heads/...` or `refs/tags/...`).
    pub git_ref: String,
    /// Pinned immutable 40-character lowercase hexadecimal commit SHA.
    pub head_sha: String,
    /// Explicit non-empty list of trusted GitHub actor logins allowed to trigger `workflow_dispatch`.
    pub allowed_actors: Vec<String>,
    /// Explicit non-empty list of approved workflow job display names.
    pub allowed_job_names: Vec<String>,
}

impl MacosNativeAllowlistEntry {
    /// Returns the repository name without the `owner/` prefix.
    #[must_use]
    pub fn repository_name(&self) -> &str {
        self.repository
            .split_once('/')
            .map_or(self.repository.as_str(), |(_, name)| name)
    }

    /// Returns whether `login` is an allowlisted trigger actor (ASCII case-insensitive).
    #[must_use]
    pub fn allows_actor(&self, login: &str) -> bool {
        self.allowed_actors
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(login))
    }

    /// Returns whether `job_name` is an allowlisted workflow job display name.
    #[must_use]
    pub fn allows_job_name(&self, job_name: &str) -> bool {
        self.allowed_job_names
            .iter()
            .any(|allowed| allowed == job_name)
    }

    /// Validates every hard invariant on this allowlist entry.
    ///
    /// # Errors
    ///
    /// Returns a concise static/descriptive error if the entry targets a forbidden repository,
    /// violates org/installation pins, uses a non-unique label prefix, or omits immutable pins.
    pub fn validate(&self) -> Result<(), String> {
        if !self
            .organization
            .eq_ignore_ascii_case(MACOS_NATIVE_APPROVED_ORGANIZATION)
        {
            return Err(format!(
                "organization {:?} must be {MACOS_NATIVE_APPROVED_ORGANIZATION}",
                self.organization
            ));
        }
        if self.organization_id != MACOS_NATIVE_APPROVED_ORGANIZATION_ID {
            return Err(format!(
                "organization_id {} must be {MACOS_NATIVE_APPROVED_ORGANIZATION_ID}",
                self.organization_id
            ));
        }
        if self.installation_id != MACOS_NATIVE_APPROVED_INSTALLATION_ID {
            return Err(format!(
                "installation_id {} must be {MACOS_NATIVE_APPROVED_INSTALLATION_ID}",
                self.installation_id
            ));
        }
        validate_private_repository_identity(
            &self.organization,
            &self.repository,
            self.repository_id,
        )?;
        if !valid_macos_scale_set_name(&self.scale_set_name) {
            return Err(format!(
                "scale_set_name {:?} must start with {MACOS_NATIVE_LABEL_PREFIX:?} and use 1..=63 lowercase letters, digits, or '-'",
                self.scale_set_name
            ));
        }
        if !valid_workflow_path(&self.workflow_path) {
            return Err(format!(
                "workflow_path {:?} must be a clean .github/workflows/*.yml or .yaml path",
                self.workflow_path
            ));
        }
        if !valid_git_ref(&self.git_ref) {
            return Err(format!(
                "git_ref {:?} must be a valid refs/heads/<branch> or refs/tags/<tag> reference",
                self.git_ref
            ));
        }
        if !valid_commit_sha(&self.head_sha) {
            return Err(format!(
                "head_sha {:?} must be a 40-character lowercase hex commit SHA",
                self.head_sha
            ));
        }
        if self.allowed_actors.is_empty()
            || self
                .allowed_actors
                .iter()
                .any(|actor| !valid_github_login(actor))
        {
            return Err("allowed_actors must be a non-empty list of valid GitHub logins".into());
        }
        if self.allowed_job_names.is_empty()
            || self
                .allowed_job_names
                .iter()
                .any(|name| !valid_job_name(name))
        {
            return Err(
                "allowed_job_names must be a non-empty list of valid workflow job names".into(),
            );
        }
        Ok(())
    }
}

/// Hub-side explicit opt-in policy for `ci:scaleset:macos-native`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MacosNativePolicy {
    enabled: bool,
    entries: Vec<MacosNativeAllowlistEntry>,
}

/// Borrowed immutable request fields matched against [`MacosNativePolicy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacosNativeMatch<'a> {
    pub organization: &'a str,
    pub installation_id: i64,
    pub repository: &'a str,
    pub repository_id: i64,
    pub scale_set_name: &'a str,
    pub workflow_path: &'a str,
    pub git_ref: &'a str,
    pub head_sha: &'a str,
    pub job_name: &'a str,
}

impl MacosNativePolicy {
    /// Returns a disabled policy (the safe default).
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            entries: Vec::new(),
        }
    }

    /// Constructs and validates an explicitly enabled policy from `entries`.
    ///
    /// # Errors
    ///
    /// Fails closed if `entries` is empty, any entry violates hard invariants, or any two entries
    /// collide on `repository_id`, `repository`, or `scale_set_name`.
    pub fn try_enabled(entries: Vec<MacosNativeAllowlistEntry>) -> Result<Self, String> {
        if entries.is_empty() {
            return Err("ORBIT_CI_MACOS_NATIVE_ALLOWLIST must contain at least one private repository entry when enabled".into());
        }
        let mut seen_repo_ids = HashSet::new();
        let mut seen_repos = HashSet::new();
        let mut seen_labels = HashSet::new();
        for entry in &entries {
            entry.validate()?;
            if !seen_repo_ids.insert(entry.repository_id) {
                return Err(format!(
                    "duplicate repository_id {} in macOS native allowlist",
                    entry.repository_id
                ));
            }
            if !seen_repos.insert(entry.repository.to_ascii_lowercase()) {
                return Err(format!(
                    "duplicate repository {:?} in macOS native allowlist",
                    entry.repository
                ));
            }
            if !seen_labels.insert(entry.scale_set_name.clone()) {
                return Err(format!(
                    "duplicate scale_set_name {:?} in macOS native allowlist",
                    entry.scale_set_name
                ));
            }
        }
        Ok(Self {
            enabled: true,
            entries,
        })
    }

    /// Parses Hub opt-in configuration from `ORBIT_CI_MACOS_NATIVE_ENABLED` and
    /// `ORBIT_CI_MACOS_NATIVE_ALLOWLIST`.
    ///
    /// # Errors
    ///
    /// Fails fast on invalid boolean syntax, malformed allowlist JSON, or policy invariant errors.
    pub fn from_env() -> anyhow::Result<Self> {
        let enabled = match std::env::var(ENV_ENABLED) {
            Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "" | "0" | "false" | "no" | "off" => false,
                "1" | "true" | "yes" | "on" => true,
                other => {
                    anyhow::bail!("{ENV_ENABLED} must be a boolean (true/false), got {other:?}")
                }
            },
            Err(std::env::VarError::NotPresent) => false,
            Err(_) => anyhow::bail!("{ENV_ENABLED} must be valid UTF-8"),
        };
        let raw_allowlist = match std::env::var(ENV_ALLOWLIST) {
            Ok(raw) => Some(raw),
            Err(std::env::VarError::NotPresent) => None,
            Err(_) => anyhow::bail!("{ENV_ALLOWLIST} must be valid UTF-8"),
        };
        if !enabled {
            if let Some(raw) = raw_allowlist
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let entries: Vec<MacosNativeAllowlistEntry> = serde_json::from_str(raw)
                    .map_err(|err| anyhow::anyhow!("invalid {ENV_ALLOWLIST} JSON: {err}"))?;
                if !entries.is_empty() {
                    Self::try_enabled(entries)
                        .map_err(|msg| anyhow::anyhow!("invalid {ENV_ALLOWLIST}: {msg}"))?;
                }
            }
            return Ok(Self::disabled());
        }
        let raw = raw_allowlist
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("{ENV_ALLOWLIST} is required when {ENV_ENABLED}=true")
            })?;
        let entries: Vec<MacosNativeAllowlistEntry> = serde_json::from_str(raw)
            .map_err(|err| anyhow::anyhow!("invalid {ENV_ALLOWLIST} JSON: {err}"))?;
        Self::try_enabled(entries).map_err(|msg| anyhow::anyhow!("invalid {ENV_ALLOWLIST}: {msg}"))
    }

    /// Whether native macOS Scale Set admission is explicitly enabled on the Hub.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// All configured allowlist entries.
    #[must_use]
    pub fn entries(&self) -> &[MacosNativeAllowlistEntry] {
        &self.entries
    }

    /// Finds an allowlisted entry by immutable numeric `repository_id`.
    #[must_use]
    pub fn find_by_repository_id(&self, repository_id: i64) -> Option<&MacosNativeAllowlistEntry> {
        if !self.enabled {
            return None;
        }
        self.entries
            .iter()
            .find(|entry| entry.repository_id == repository_id)
    }

    /// Finds the single allowlisted entry matching every immutable request field.
    #[must_use]
    pub fn match_request(&self, req: &MacosNativeMatch<'_>) -> Option<&MacosNativeAllowlistEntry> {
        if !self.enabled {
            return None;
        }
        self.entries.iter().find(|entry| {
            entry.organization.eq_ignore_ascii_case(req.organization)
                && entry.installation_id == req.installation_id
                && entry.repository.eq_ignore_ascii_case(req.repository)
                && entry.repository_id == req.repository_id
                && entry.scale_set_name == req.scale_set_name
                && entry.workflow_path == req.workflow_path
                && entry.git_ref == req.git_ref
                && entry.head_sha.eq_ignore_ascii_case(req.head_sha)
                && entry.allows_job_name(req.job_name)
        })
    }
}

/// Validates a repository slug and numeric ID against hard forbidden-repository rules.
///
/// # Errors
///
/// Refuses public `hardimpactdev/orbit`, Linux Sabre fixture
/// `hardimpactdev/orbit-ci-sabre-proof-20261215`, non-positive IDs, and malformed `owner/name`
/// slugs.
pub fn validate_private_repository_identity(
    organization: &str,
    repository: &str,
    repository_id: i64,
) -> Result<(), String> {
    if repository_id <= 0 {
        return Err(
            "repository_id must be a positive immutable numeric GitHub repository ID".into(),
        );
    }
    if repository_id == FORBIDDEN_PUBLIC_REPOSITORY_ID
        || repository.eq_ignore_ascii_case(FORBIDDEN_PUBLIC_REPOSITORY)
    {
        return Err(format!(
            "public repository {FORBIDDEN_PUBLIC_REPOSITORY} is permanently forbidden on {MACOS_NATIVE_NODE}"
        ));
    }
    if repository_id == FORBIDDEN_SABRE_REPOSITORY_ID
        || repository.eq_ignore_ascii_case(FORBIDDEN_SABRE_REPOSITORY)
    {
        return Err(format!(
            "Linux Sabre fixture repository {FORBIDDEN_SABRE_REPOSITORY} is permanently forbidden on {MACOS_NATIVE_NODE}"
        ));
    }
    let Some((owner, name)) = repository.split_once('/') else {
        return Err("repository must be in 'owner/name' form".into());
    };
    if !owner.eq_ignore_ascii_case(organization)
        || name.is_empty()
        || name.len() > 100
        || name.contains('/')
        || name.contains("..")
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(format!(
            "repository {repository:?} must be a valid private repository under {organization}"
        ));
    }
    Ok(())
}

/// Whether `name` is a valid dedicated native macOS Scale Set name (`orbit-ci-nick-*`).
#[must_use]
pub fn valid_macos_scale_set_name(name: &str) -> bool {
    name != FORBIDDEN_SABRE_SCALE_SET_NAME
        && (1..=63).contains(&name.len())
        && name.starts_with(MACOS_NATIVE_LABEL_PREFIX)
        && name.len() > MACOS_NATIVE_LABEL_PREFIX.len()
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Whether `path` is a clean workflow file under `.github/workflows/`.
#[must_use]
pub fn valid_workflow_path(path: &str) -> bool {
    let Some(file) = path.strip_prefix(".github/workflows/") else {
        return false;
    };
    !file.is_empty()
        && path.len() <= 255
        && !file.contains('/')
        && !file.contains("..")
        && (file.ends_with(".yml") || file.ends_with(".yaml"))
        && file
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Whether `git_ref` is a valid `refs/heads/<branch>` or `refs/tags/<tag>` reference.
#[must_use]
pub fn valid_git_ref(git_ref: &str) -> bool {
    let Some(rest) = git_ref
        .strip_prefix("refs/heads/")
        .or_else(|| git_ref.strip_prefix("refs/tags/"))
    else {
        return false;
    };
    orbit_proto::is_valid_branch(rest)
}

/// Whether `sha` is a 40-character lowercase hexadecimal commit SHA.
#[must_use]
pub fn valid_commit_sha(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether `name` is a safe workflow job display name.
#[must_use]
pub fn valid_job_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.trim() == name
        && name.bytes().all(|b| (0x20..0x7f).contains(&b))
}

/// Whether `login` is a valid GitHub user login.
#[must_use]
pub fn valid_github_login(login: &str) -> bool {
    (1..=39).contains(&login.len())
        && !login.starts_with('-')
        && !login.ends_with('-')
        && login
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entry() -> MacosNativeAllowlistEntry {
        MacosNativeAllowlistEntry {
            organization: MACOS_NATIVE_APPROVED_ORGANIZATION.to_owned(),
            organization_id: MACOS_NATIVE_APPROVED_ORGANIZATION_ID,
            installation_id: MACOS_NATIVE_APPROVED_INSTALLATION_ID,
            repository: "hardimpactdev/orbit-ci-nick-proof".to_owned(),
            repository_id: 1_500_000_001,
            scale_set_name: "orbit-ci-nick-macos-proof".to_owned(),
            workflow_path: ".github/workflows/orbit-nick-macos-proof.yml".to_owned(),
            git_ref: "refs/heads/main".to_owned(),
            head_sha: "1111111111111111111111111111111111111111".to_owned(),
            allowed_actors: vec!["nckrtl".to_owned()],
            allowed_job_names: vec![
                "macos-swift-a".to_owned(),
                "macos-swift-b".to_owned(),
                "macos-swift-c".to_owned(),
            ],
        }
    }

    #[test]
    fn policy_rejects_public_repo_sabre_fixture_and_non_nick_labels() {
        assert!(!MacosNativePolicy::disabled().is_enabled());
        assert!(MacosNativePolicy::try_enabled(vec![]).is_err());

        let mut public_entry = sample_entry();
        public_entry.repository = FORBIDDEN_PUBLIC_REPOSITORY.to_owned();
        assert!(MacosNativePolicy::try_enabled(vec![public_entry]).is_err());

        let mut public_id_entry = sample_entry();
        public_id_entry.repository_id = FORBIDDEN_PUBLIC_REPOSITORY_ID;
        assert!(MacosNativePolicy::try_enabled(vec![public_id_entry]).is_err());

        let mut sabre_entry = sample_entry();
        sabre_entry.repository = FORBIDDEN_SABRE_REPOSITORY.to_owned();
        assert!(MacosNativePolicy::try_enabled(vec![sabre_entry]).is_err());

        let mut sabre_id_entry = sample_entry();
        sabre_id_entry.repository_id = FORBIDDEN_SABRE_REPOSITORY_ID;
        assert!(MacosNativePolicy::try_enabled(vec![sabre_id_entry]).is_err());

        let mut sabre_label = sample_entry();
        sabre_label.scale_set_name = FORBIDDEN_SABRE_SCALE_SET_NAME.to_owned();
        assert!(MacosNativePolicy::try_enabled(vec![sabre_label]).is_err());

        let mut generic_label = sample_entry();
        generic_label.scale_set_name = "orbit-ci-shared".to_owned();
        assert!(MacosNativePolicy::try_enabled(vec![generic_label]).is_err());

        let ok = MacosNativePolicy::try_enabled(vec![sample_entry()]).expect("valid entry");
        assert!(ok.is_enabled());
        assert!(ok.find_by_repository_id(1_500_000_001).is_some());
    }
}
