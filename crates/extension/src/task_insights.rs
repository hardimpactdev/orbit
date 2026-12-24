//! The typed task delivery summary exposed by Factory to other extensions.

use std::{collections::BTreeMap, ops::Range};

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use orbit_proto::conn::Usage;
use serde::{Deserialize, Serialize};

use crate::{Host, HostResult};

/// Reads task delivery summaries from the Gateway's recorded task history.
pub trait TaskInsights: Send + Sync + 'static {
    /// Returns Projects with completion, failure, merge, or `needs_attention` activity in the half-open UTC window.
    ///
    /// # Errors
    ///
    /// Returns a refusal if Factory is disabled or its task history cannot be read.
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

/// Nearest-rank percentiles in seconds, with one sample per successfully delivered task.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TaskCycleTime {
    /// Successful tasks with a recorded start and a nonnegative elapsed time.
    pub samples: usize,
    /// 50th percentile, absent when there are no samples.
    pub p50: Option<f64>,
    /// 90th percentile, absent when there are no samples.
    pub p90: Option<f64>,
    /// 95th percentile, absent when there are no samples.
    pub p95: Option<f64>,
}

/// The tokens of one stored Conn usage snapshot: input with cache reads and writes, output with reasoning, and the usage
/// its provider counted apart for subagents. Usage with no turn, or with a turn whose usage is missing, is unknown.
/// Task insights and the task reads both count with it.
#[must_use]
pub fn agent_tokens(usage: Option<&str>) -> Option<u64> {
    let usage: Usage = serde_json::from_str(usage?).ok()?;
    let totals = &usage.totals;
    (totals.turns > 0 && usage.turns_without_usage == 0).then(|| {
        totals.input_tokens
            + totals.output_tokens
            + totals.other_input_tokens
            + totals.other_output_tokens
    })
}

#[cfg(test)]
mod tests {
    use super::agent_tokens;

    #[test]
    fn agent_tokens_count_every_reported_token_and_only_complete_usage() {
        let usage = |turns: u64, without: u64| {
            serde_json::json!({
                "threadId": "t",
                "totals": {
                    "inputTokens": 1000, "cachedInputTokens": 600, "cacheCreationTokens": 100,
                    "outputTokens": 200, "reasoningTokens": 50,
                    "otherInputTokens": 30, "otherOutputTokens": 7, "turns": turns
                },
                "models": [],
                "turnsWithoutUsage": without,
                "costUsd": null,
                "costSource": "unreported"
            })
            .to_string()
        };
        assert_eq!(agent_tokens(Some(&usage(2, 0))), Some(1237));
        assert_eq!(agent_tokens(Some(&usage(2, 1))), None);
        assert_eq!(agent_tokens(Some(&usage(0, 0))), None);
        assert_eq!(agent_tokens(None), None);
    }
}
