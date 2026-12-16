//! Explicit opt-in policy and private repository allowlist for native macOS GitHub Actions Scale
//! Set execution (`ci:scaleset:macos-native`) targeting the sealed `macos_native` runner on `nick`.
//!
//! # Security & Trust Model
//!
//! - Disabled by default (`ORBIT_CI_MACOS_NATIVE_ENABLED` unset/false and empty allowlist).
//! - Both host-wide slots on `nick` execute bare-host under the same unprivileged macOS user
//!   (`ci-runner`, UID 503). Consequently, **all writers to every allowlisted private repository
//!   must be mutually trusted**, and operators must only allowlist private repositories whose
//!   collaborators and workflow authors belong to that shared trust boundary.
//! - Public repositories (`hardimpactdev/orbit`), forks, the Linux Sabre proof fixture
//!   (`hardimpactdev/orbit-ci-sabre-proof-20261215`), non-`nick` nodes, non-`workflow_dispatch`
//!   triggers, and labels outside the dedicated `orbit-ci-nick-*` namespace are permanently
//!   refused.
//! - Because real GitHub Actions Scale Set JIT configurations bind to a Scale Set rather than a
//!   specific `runnerRequestId`, each allowlist entry pins **one unique `orbit-ci-nick-*` label to
//!   one exact workflow `job_name`** on a private repository. Multiple entries may target the same
//!   private repository as long as each entry has a distinct `scale_set_name` and distinct
//!   `(repository_id, workflow_path, job_name)`.

use std::collections::{HashMap, HashSet};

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

/// One explicitly allowlisted private repository job workload permitted to run on `nick`.
///
/// Each entry maps one unique `orbit-ci-nick-*` Scale Set label to one exact workflow job name on
/// a private repository whose writers are mutually trusted.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacosNativeAllowlistEntry {
    /// Approved organization login (`hardimpactdev`).
    pub organization: String,
    /// Approved immutable numeric organization ID (`217877383`).
    pub organization_id: i64,
    /// Approved existing GitHub App installation ID (`164772419`).
    pub installation_id: i64,
    /// Private repository slug (`owner/name`). Never public `orbit`, forks, or Sabre fixture.
    pub repository: String,
    /// Immutable positive numeric GitHub repository ID.
    pub repository_id: i64,
    /// Globally unique Scale Set name and sole runner label starting with `orbit-ci-nick-`.
    pub scale_set_name: String,
    /// Pinned workflow path under `.github/workflows/*.yml` or `.yaml`.
    pub workflow_path: String,
    /// Pinned full git ref (`refs/heads/...` or `refs/tags/...`).
    pub git_ref: String,
    /// Pinned immutable 40-character lowercase hexadecimal commit SHA.
    pub head_sha: String,
    /// Explicit non-empty list of trusted GitHub actor logins allowed to trigger `workflow_dispatch`.
    pub allowed_actors: Vec<String>,
    /// Exact single approved workflow job display name pinned to `scale_set_name`.
    pub job_name: String,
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

    /// Returns whether `job_name` matches the single pinned workflow job display name.
    #[must_use]
    pub fn matches_job_name(&self, job_name: &str) -> bool {
        self.job_name == job_name
    }

    /// Validates every hard invariant on this allowlist entry.
    ///
    /// # Errors
    ///
    /// Returns a concise descriptive error if the entry targets a forbidden repository, violates
    /// org/installation pins, uses a non-unique label prefix, or omits immutable pins.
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
        if !valid_job_name(&self.job_name) {
            return Err("job_name must be a valid pinned workflow job display name".into());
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
    /// Permits multiple entries targeting the same private repository when each entry has a
    /// globally unique `scale_set_name`, agrees on `(repository_id, repository)`, and pins a
    /// distinct `(repository_id, workflow_path, job_name)`.
    ///
    /// # Errors
    ///
    /// Fails closed if `entries` is empty, any entry violates hard invariants, two entries collide
    /// on `scale_set_name` or `(repository_id, workflow_path, job_name)`, or a `repository_id` and
    /// `repository` slug disagree across entries.
    pub fn try_enabled(entries: Vec<MacosNativeAllowlistEntry>) -> Result<Self, String> {
        if entries.is_empty() {
            return Err("ORBIT_CI_MACOS_NATIVE_ALLOWLIST must contain at least one private repository entry when enabled".into());
        }
        let mut repo_id_to_slug: HashMap<i64, String> = HashMap::new();
        let mut slug_to_repo_id: HashMap<String, i64> = HashMap::new();
        let mut seen_labels: HashSet<String> = HashSet::new();
        let mut seen_repo_jobs: HashSet<(i64, String, String)> = HashSet::new();

        for entry in &entries {
            entry.validate()?;
            let slug_lower = entry.repository.to_ascii_lowercase();
            if let Some(existing_slug) = repo_id_to_slug.get(&entry.repository_id) {
                if existing_slug != &slug_lower {
                    return Err(format!(
                        "repository_id {} maps to conflicting repositories {:?} and {:?}",
                        entry.repository_id, existing_slug, entry.repository
                    ));
                }
            } else {
                repo_id_to_slug.insert(entry.repository_id, slug_lower.clone());
            }
            if let Some(&existing_id) = slug_to_repo_id.get(&slug_lower) {
                if existing_id != entry.repository_id {
                    return Err(format!(
                        "repository {:?} maps to conflicting repository_id values {} and {}",
                        entry.repository, existing_id, entry.repository_id
                    ));
                }
            } else {
                slug_to_repo_id.insert(slug_lower, entry.repository_id);
            }
            if !seen_labels.insert(entry.scale_set_name.clone()) {
                return Err(format!(
                    "duplicate scale_set_name {:?} in macOS native allowlist",
                    entry.scale_set_name
                ));
            }
            let job_key = (
                entry.repository_id,
                entry.workflow_path.clone(),
                entry.job_name.clone(),
            );
            if !seen_repo_jobs.insert(job_key) {
                return Err(format!(
                    "duplicate (repository_id={}, workflow_path={:?}, job_name={:?}) in macOS native allowlist",
                    entry.repository_id, entry.workflow_path, entry.job_name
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

    /// Finds an allowlisted entry by its globally unique `scale_set_name`.
    #[must_use]
    pub fn find_by_scale_set_name(
        &self,
        scale_set_name: &str,
    ) -> Option<&MacosNativeAllowlistEntry> {
        if !self.enabled {
            return None;
        }
        self.entries
            .iter()
            .find(|entry| entry.scale_set_name == scale_set_name)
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
                && entry.matches_job_name(req.job_name)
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

    fn sample_entry(scale_set_name: &str, job_name: &str) -> MacosNativeAllowlistEntry {
        MacosNativeAllowlistEntry {
            organization: MACOS_NATIVE_APPROVED_ORGANIZATION.to_owned(),
            organization_id: MACOS_NATIVE_APPROVED_ORGANIZATION_ID,
            installation_id: MACOS_NATIVE_APPROVED_INSTALLATION_ID,
            repository: "hardimpactdev/orbit-ci-nick-proof".to_owned(),
            repository_id: 1_500_000_001,
            scale_set_name: scale_set_name.to_owned(),
            workflow_path: ".github/workflows/orbit-nick-macos-proof.yml".to_owned(),
            git_ref: "refs/heads/main".to_owned(),
            head_sha: "1111111111111111111111111111111111111111".to_owned(),
            allowed_actors: vec!["nckrtl".to_owned()],
            job_name: job_name.to_owned(),
        }
    }

    #[test]
    fn policy_rejects_public_repo_sabre_fixture_and_non_nick_labels() {
        assert!(!MacosNativePolicy::disabled().is_enabled());
        assert!(MacosNativePolicy::try_enabled(vec![]).is_err());

        let mut public_entry = sample_entry("orbit-ci-nick-macos-proof-a", "macos-swift-a");
        public_entry.repository = FORBIDDEN_PUBLIC_REPOSITORY.to_owned();
        assert!(MacosNativePolicy::try_enabled(vec![public_entry]).is_err());

        let mut public_id_entry = sample_entry("orbit-ci-nick-macos-proof-a", "macos-swift-a");
        public_id_entry.repository_id = FORBIDDEN_PUBLIC_REPOSITORY_ID;
        assert!(MacosNativePolicy::try_enabled(vec![public_id_entry]).is_err());

        let mut sabre_entry = sample_entry("orbit-ci-nick-macos-proof-a", "macos-swift-a");
        sabre_entry.repository = FORBIDDEN_SABRE_REPOSITORY.to_owned();
        assert!(MacosNativePolicy::try_enabled(vec![sabre_entry]).is_err());

        let mut sabre_id_entry = sample_entry("orbit-ci-nick-macos-proof-a", "macos-swift-a");
        sabre_id_entry.repository_id = FORBIDDEN_SABRE_REPOSITORY_ID;
        assert!(MacosNativePolicy::try_enabled(vec![sabre_id_entry]).is_err());

        let mut sabre_label = sample_entry("orbit-ci-nick-macos-proof-a", "macos-swift-a");
        sabre_label.scale_set_name = FORBIDDEN_SABRE_SCALE_SET_NAME.to_owned();
        assert!(MacosNativePolicy::try_enabled(vec![sabre_label]).is_err());

        let mut generic_label = sample_entry("orbit-ci-nick-macos-proof-a", "macos-swift-a");
        generic_label.scale_set_name = "orbit-ci-shared".to_owned();
        assert!(MacosNativePolicy::try_enabled(vec![generic_label]).is_err());
    }

    #[test]
    fn policy_allows_multiple_distinct_labels_per_repo_and_rejects_collisions() {
        let a = sample_entry("orbit-ci-nick-macos-proof-a", "macos-swift-a");
        let b = sample_entry("orbit-ci-nick-macos-proof-b", "macos-swift-b");
        let c = sample_entry("orbit-ci-nick-macos-proof-c", "macos-swift-c");

        let ok = MacosNativePolicy::try_enabled(vec![a.clone(), b.clone(), c.clone()])
            .expect("distinct labels pinned to distinct jobs on one repo are allowed");
        assert!(ok.is_enabled());
        assert_eq!(ok.entries().len(), 3);
        assert!(
            ok.find_by_scale_set_name("orbit-ci-nick-macos-proof-b")
                .is_some()
        );

        // Duplicate label across distinct jobs must fail closed.
        let dup_label = sample_entry("orbit-ci-nick-macos-proof-a", "macos-swift-b");
        assert!(MacosNativePolicy::try_enabled(vec![a.clone(), dup_label]).is_err());

        // Duplicate (repo, workflow, job_name) across distinct labels must fail closed.
        let dup_job = sample_entry("orbit-ci-nick-macos-proof-x", "macos-swift-a");
        assert!(MacosNativePolicy::try_enabled(vec![a.clone(), dup_job]).is_err());

        // Conflicting repo ID for the same repo slug must fail closed.
        let mut conflicting_id = b.clone();
        conflicting_id.repository_id = 1_500_000_099;
        assert!(MacosNativePolicy::try_enabled(vec![a.clone(), conflicting_id]).is_err());

        // Conflicting repo slug for the same repo ID must fail closed.
        let mut conflicting_slug = b;
        conflicting_slug.repository = "hardimpactdev/orbit-ci-nick-other".to_owned();
        assert!(MacosNativePolicy::try_enabled(vec![a, conflicting_slug]).is_err());
    }
}
