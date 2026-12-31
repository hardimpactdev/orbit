//! The rolling task delivery summary that Tasks gives Metrics to scrape, and the report beside it. The Metrics node computes
//! both.

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
pub use orbit_proto::task_insights::*;
use serde_json::json;

use crate::{Host, HostResult, Refusal};

/// Gets the rolling task delivery summaries from the Metrics node.
pub trait TaskInsights: Send + Sync + 'static {
    /// Returns Projects with completion, failure, merge, or `needs_attention` activity, or a task start with a tracked
    /// queue wait, in the [`ROLLING`] up to `now` with its millisecond. Every change on record is in it: while the node is
    /// about to get one, this waits some seconds. It reads no task on the Hub.
    ///
    /// # Errors
    ///
    /// Returns a refusal if Tasks is disabled, and [`Unavailable`] if the node has no answer or an expired one. An answer is
    /// never partial.
    fn rolling<'a>(
        &'a self,
        host: &'a dyn Host,
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, HostResult<Vec<ProjectTaskInsights>>>;
}

/// Finds the node that computes the Tasks report. Metrics implements it.
pub trait MetricsNode: Send + Sync + 'static {
    /// The identity of the node that Metrics runs on. `None` while its switch is off, it is placed on no node, or that node is
    /// gone or no longer has a role that Metrics runs on.
    ///
    /// # Errors
    ///
    /// Returns a refusal if the placement cannot be read.
    fn find<'a>(&'a self, host: &'a dyn Host) -> BoxFuture<'a, HostResult<Option<String>>>;
}

/// Why there is no Tasks report or rolling summary now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(clippy::exhaustive_enums, reason = "each one has its own words")]
pub enum Unavailable {
    /// Metrics is off or on no node, and only its node computes them.
    Metrics,
    /// The node did not answer, or not as this Hub asked.
    Node,
    /// The node's copy of the task facts is not complete yet.
    CatchingUp,
}

impl Unavailable {
    /// The refusal of a request for it: a 503 `task_insights.unavailable` whose details name the `reason`.
    #[must_use]
    pub fn refusal(self) -> Refusal {
        let (reason, message) = match self {
            Self::Metrics => (
                "metrics_missing",
                "The Metrics node computes task insights. Enable Metrics to use them.",
            ),
            Self::Node => (
                "node_unavailable",
                "The Metrics node did not answer. Check that it is online and that its agent is up to date.",
            ),
            Self::CatchingUp => (
                "catching_up",
                "The Metrics node is still copying the task history. Try again in a minute.",
            ),
        };
        Refusal::new(503, "task_insights.unavailable", message)
            .with_details(json!({"reason": reason}))
    }
}
