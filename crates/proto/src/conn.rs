//! Conn observations from a node and the inventory the node reconciles against.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The running Instance IDs served by the requesting node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inventory {
    pub instances: Vec<u64>,
}

/// A node requests its inventory from the Gateway on its own subject.
pub fn inventory_subject(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.conn_inventory")
}

/// An invalidation after the Gateway commits an inventory change.
pub fn inventory_changed(prefix: &str) -> String {
    format!("{prefix}.conn.inventory_changed")
}

/// The node that owns this subject supplies the observation. Consumers obtain the node from the subject.
pub fn observation_subject(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.conn_observations")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    pub instance_id: u64,
    pub event_id: String,
    pub thread_id: String,
    pub project_id: String,
    pub delegated: bool,
    pub occurred_at: DateTime<Utc>,
    pub initial: bool,
    #[serde(flatten)]
    pub event: Event,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// The run ended. The agent may still be at work: see [`Event::WorkSettled`].
    TurnFinished {
        run_id: String,
    },
    /// The thread's work is settled after a run ended: the node asked Conn Server
    /// (`conn_thread_wait` with `untilDelegatedWorkSettled`) and it answered. No run is active
    /// or queued, no request is pending, no subagent works or owes its result, and no awaited
    /// background command or monitor runs. `run_id` is the run Conn names as the result.
    WorkSettled {
        run_id: String,
        /// The receipt files in the task instance's receipts folder when the work settled, read
        /// then: this thread's newest runs first, bounded in count and size. The Tasks
        /// extension picks the one it can use.
        receipts: Vec<RunReceipt>,
    },
    /// Conn Server refused, for good, to report when this thread's work settles after the run
    /// `run_id` ended (the session or the tool was refused). `message` is Conn's refusal,
    /// without secrets.
    WaitRefused {
        run_id: String,
        message: String,
    },
    TurnFailed {
        run_id: String,
        error_class: Option<String>,
        error_code: Option<String>,
    },
    Input {
        request_id: String,
        run_id: Option<String>,
    },
    Approval {
        request_id: String,
        run_id: Option<String>,
    },
    Cleared {
        request_id: String,
    },
}

/// One run's receipt file, as the node read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunReceipt {
    pub run_id: String,
    pub receipt: ReceiptFile,
}

/// The host only reads the file. The Tasks extension owns receipt schema validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "text", rename_all = "snake_case")]
pub enum ReceiptFile {
    Missing,
    Invalid,
    Unreadable,
    Present(String),
}

/// Cumulative counts from Conn's sidecar usage route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tokens {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_creation_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub other_input_tokens: u64,
    pub other_output_tokens: u64,
    pub turns: u64,
}

/// Usage attributed to one provider and model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsage {
    pub provider: String,
    pub model: String,
    #[serde(flatten)]
    pub tokens: Tokens,
}

/// Where a thread's USD cost came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostSource {
    ProviderReported,
    Unreported,
    Estimated,
}

/// A thread's cumulative usage from Conn, with optional Gateway cost estimation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub thread_id: String,
    pub totals: Tokens,
    pub models: Vec<ModelUsage>,
    pub turns_without_usage: u64,
    pub cost_usd: Option<f64>,
    pub cost_source: CostSource,
}

/// A thread's cumulative line diff through its latest completed checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LineDiff {
    pub thread_id: String,
    pub turns: u64,
    pub files: u64,
    pub additions: u64,
    pub deletions: u64,
}
