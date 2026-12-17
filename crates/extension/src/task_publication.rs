//! The typed hook Tasks calls after a task pull request publication commits (`ci.actions_observe`, chart
//! `docs/flows/ci/actions-observe.mmd`, publication hint).

use orbit_proto::instance_check::Commit;

/// A task pull request that Tasks published or republished. Tasks sends it only after the transaction that records
/// the publication commits. A rolled-back publication sends nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPublished {
    /// The published task.
    pub task: i64,
    /// GitHub's ID for the repository the pull request targets.
    pub repository_id: i64,
    /// The pull request number in that repository.
    pub pull_request: u64,
    /// The published head commit.
    pub head: Commit,
}

/// Hears committed task publications. The Gateway binds one that asks the Actions observer to refresh the
/// published head. Tasks runs without a binding too.
pub trait TaskPublicationHook: Send + Sync + 'static {
    /// Takes note of `publication` and returns at once. It cannot fail, slow down or retry the publication: any work
    /// it starts runs in the background and keeps its failures to itself.
    fn published(&self, publication: TaskPublished);
}
