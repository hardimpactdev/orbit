//! Credential-free node orders for exporting and verifying a reviewed task branch.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::bulk::Carrier;
use crate::instance_check::Commit;

/// Matches the Git primitive's bounded guest export.
pub const MAX_BUNDLE_BYTES: u64 = 16 * 1024 * 1024;

/// Time allowed to send the bundle from the node.
pub const UPLOAD_TIMEOUT: Duration = Duration::from_secs(45);

/// Time allowed for the complete node order, including guest verification.
pub const EXPORT_TIMEOUT: Duration = Duration::from_secs(90);

/// Refusal used when the guest no longer has the reviewed commit checked out on the task branch.
pub const HEAD_DRIFT: &str = "tasks.head_drift";

/// Refusal of [`VerifyCheckout::clean`] when the checkout has staged, unstaged or untracked changes.
pub const CHECKOUT_DIRTY: &str = "tasks.checkout_dirty";

/// The requested Git state of the guest checkout.
#[derive(Debug, Serialize, Deserialize)]
pub struct TaskCheckout {
    /// The restricted Instance assigned to the task.
    pub instance_id: u64,
    /// The branch that must be checked out.
    pub branch: String,
    /// The exact commit the peer reviewed.
    pub commit: Commit,
}

/// What `instance.task_verify` checks.
#[derive(Debug, Serialize, Deserialize)]
pub struct VerifyCheckout {
    #[serde(flatten)]
    pub checkout: TaskCheckout,
    /// Also refuse a checkout with changes that are not committed. Only the run of a workflow asks for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clean: bool,
}

/// The answer to an order with [`VerifyCheckout::clean`]. An agent that does not know the field answers `null`, which
/// says nothing about the changes, so the Hub takes only this for a clean checkout.
#[derive(Debug, Serialize, Deserialize)]
pub struct CleanCheckout {
    pub clean: bool,
}

/// An export of the reviewed task branch from the host node to the Hub.
#[derive(Debug, Serialize, Deserialize)]
pub struct Export {
    /// The branch and reviewed commit to export.
    #[serde(flatten)]
    pub checkout: TaskCheckout,
    /// A unique subject token for this transfer.
    pub object: Uuid,
    /// The commit the task Instance was cloned from. The Hub fetches it from origin.
    pub base: Commit,
    /// Whether the bundle goes into the node's out-bucket or up the bulk lane.
    #[serde(default, skip_serializing_if = "Carrier::is_nats")]
    pub carrier: Carrier,
}

/// Fast-forward the delivered checkout to a proven push. Only the host sees the read token.
#[derive(Serialize, Deserialize)]
pub struct SyncTaskHead {
    #[serde(flatten)]
    pub checkout: TaskCheckout,
    pub published: Commit,
    pub starting_commit: Commit,
    pub repository_url: String,
    pub source_token: String,
}

/// Updates the task checkout's tracking ref for the default branch. The read grant stays on the node.
#[derive(Serialize, Deserialize)]
pub struct FetchMergeBase {
    #[serde(flatten)]
    pub checkout: TaskCheckout,
    pub base: Commit,
    pub base_branch: String,
    /// The commit already present in the checkout from its seed.
    pub starting_commit: Commit,
    pub repository_url: String,
    pub source_token: String,
}
