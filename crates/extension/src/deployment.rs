//! The typed signal that a live release settled ([`crate::Extension::deployment_settled`]), so the Tasks extension can
//! tell whether a merged task's commit reached production (`task/publish-and-merge`).

use chrono::{DateTime, Utc};

/// What kind of release settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeploymentSource {
    /// A `hub.release` of the Hub's own release repository swapped (or failed to swap) the live Hub.
    HubRelease,
    /// A deploy or rollback of a Project's live Instance: a production Instance, or the default when the Project has
    /// no production Instance. Feature and task Instances never send it.
    InstanceDeploy,
}

/// How the release settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeploymentOutcome {
    /// `target_commit` serves and passed its verification.
    Verified,
    /// The release of `target_commit` failed; `displaced_commit`, when known, still serves.
    Failed,
    /// `displaced_commit` was taken out of service and `target_commit` restored.
    RolledBack,
}

impl DeploymentOutcome {
    /// The stored and shown name: `verified`, `failed` or `rolled_back`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Failed => "failed",
            Self::RolledBack => "rolled_back",
        }
    }
}

/// A live release that settled, sent once its record committed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeploymentSettled {
    /// What released.
    pub source: DeploymentSource,
    /// The Project an [`DeploymentSource::InstanceDeploy`] is about; `None` for a Hub release, whose Projects are
    /// those on the Hub's configured release repository ([`crate::Host::hub_release_projects`]).
    pub project_id: Option<i64>,
    /// The release's stable identity: `hub_release:<id>` or `deployment:<id>`.
    pub release_id: String,
    /// How it settled.
    pub outcome: DeploymentOutcome,
    /// The commit deployed (verified or failed) or restored (rolled back), when known.
    pub target_commit: Option<String>,
    /// The commit that served before a failed release, or the one a rollback took out of service, when known.
    pub displaced_commit: Option<String>,
    /// When the release settled.
    pub settled_at: DateTime<Utc>,
}

/// A deploy or rollback of an Instance that succeeded ([`crate::Extension::instance_deployed`]). The Instance is a production one or
/// the default of its Project, also when that has both. A feature or task Instance never sends it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_structs,
    reason = "the Hub fills in every field from the deployment record"
)]
pub struct InstanceDeployed {
    /// The Instance that runs it now.
    pub instance_id: i64,
    /// The deployment. A later one of an Instance has a higher ID, also when it goes back to an earlier release.
    pub deployment_id: i64,
    /// The commit that it deployed or went back to, when known.
    pub commit: Option<String>,
}

/// A deploy of a production Instance that succeeded.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_structs,
    reason = "the Hub fills in every field from the deployment record"
)]
pub struct ProductionRelease {
    /// `deployment:<id>`, as [`DeploymentSettled::release_id`] names it.
    pub release_id: String,
    /// The commit it deployed, when known.
    pub commit: Option<String>,
    /// When the deploy finished, as its record says.
    pub finished_at: DateTime<Utc>,
}

/// The production releases of a Project that the deployment history still has.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_structs,
    reason = "the Hub fills in every field from the deployment history"
)]
pub struct ProductionReleases {
    /// The first one that finished comes first.
    pub found: Vec<ProductionRelease>,
    /// A production Instance keeps only its newest deployments: earlier ones than this can be gone. `None` when none is.
    pub complete_since: Option<DateTime<Utc>>,
}

/// Whether the fleet runs what a merged commit on the Hub's release repository needs besides the Hub itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HubReleaseRollout {
    /// Every Hub-managed runtime the commit needs is rolled out (or it only needs the Hub or no shipped runtime).
    RolledOut,
    /// A Hub-managed runtime the commit needs is not rolled out yet, or its release plan could not be read.
    Waiting,
    /// The commit changed only shipped runtimes the Hub does not deploy (such as Conn or an Apple app).
    Untracked,
}
