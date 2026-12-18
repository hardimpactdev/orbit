//! The typed signal that a live release settled ([`crate::Extension::deployment_settled`]), so the Tasks extension can
//! tell whether a merged task's commit reached production (`task/publish-and-merge`).

use chrono::{DateTime, Utc};

/// What kind of release settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeploymentSource {
    /// A `gateway.release` of the Gateway's own release repository swapped (or failed to swap) the live Gateway.
    GatewayRelease,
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
    /// The Project an [`DeploymentSource::InstanceDeploy`] is about; `None` for a Gateway release, whose Projects are
    /// those on the Gateway's configured release repository ([`crate::Host::gateway_release_projects`]).
    pub project_id: Option<i64>,
    /// The release's stable identity: `gateway_release:<id>` or `deployment:<id>`.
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
