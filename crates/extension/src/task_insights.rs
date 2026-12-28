//! The typed task delivery summary exposed by Tasks to other extensions.

use std::{collections::BTreeMap, ops::Range};

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};

use crate::{Host, HostResult};

/// Reads task delivery summaries from the Hub's recorded task history.
pub trait TaskInsights: Send + Sync + 'static {
    /// Returns Projects with completion, failure, merge, or `needs_attention` activity, or a task start with a tracked
    /// queue wait, in the half-open UTC window.
    ///
    /// # Errors
    ///
    /// Returns a refusal if Tasks is disabled or its task history cannot be read.
    fn summary<'a>(
        &'a self,
        host: &'a dyn Host,
        project_id: Option<i64>,
        window: Range<DateTime<Utc>>,
    ) -> BoxFuture<'a, HostResult<Vec<ProjectTaskInsights>>>;
}

/// Recorded task delivery for a Project over the requested window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectTaskInsights {
    /// The stable Project ID.
    pub project_id: i64,
    /// Lifecycle outcomes and PR merges recorded in the window.
    pub throughput: TaskThroughput,
    /// Elapsed time from task start to merge or completion.
    pub cycle_time_seconds: TaskCycleTime,
    /// For each task started in the window, the part of its last wait in `todo` with no unresolved blocker.
    pub unblocked_queue_wait_seconds: TaskCycleTime,
    /// For the same tasks, the part of that wait with an unresolved blocker.
    pub blocked_by_wait_seconds: TaskCycleTime,
    /// Recorded review receipts for the included task groups, including subtask reviews.
    pub review_rounds: u64,
    /// The `needs_attention` flags of the Project's top-level tasks raised in the window, by reason, whether still open
    /// or cleared since.
    pub failure_causes: BTreeMap<String, u64>,
}

/// Counts of top-level task events. A task may both complete and merge in the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TaskThroughput {
    /// Tasks completed in the window.
    pub completed: u64,
    /// Tasks failed in the window.
    pub failed: u64,
    /// Tasks whose pull request merged in the window.
    pub merged: u64,
}

/// Nearest-rank percentiles in seconds, with at most one sample per task.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TaskCycleTime {
    /// Tasks with a recorded, nonnegative elapsed time.
    pub samples: usize,
    /// 50th percentile, absent when there are no samples.
    pub p50: Option<f64>,
    /// 90th percentile, absent when there are no samples.
    pub p90: Option<f64>,
    /// 95th percentile, absent when there are no samples.
    pub p95: Option<f64>,
}
