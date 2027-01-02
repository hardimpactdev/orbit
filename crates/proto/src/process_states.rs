//! What a node sees of its Orbit Processes, once a minute, and how the Hub keeps up with it.
//!
//! A [`Report`] says what changed since the one that the Hub took last, and everything after a new connection or when the Hub
//! asks for it ([`Reply`]). One that changes nothing still says that the node looked.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The agent reports what it sees of its Processes.
pub const CAPABILITY: &str = "process.states";

/// How often a node looks, in seconds.
pub const EVERY_SECS: u64 = 60;

/// The most Processes that one report may name.
pub const MAX_PROCESSES: usize = 5_000;

/// The subject a node reports on. `*` stands for every node.
#[must_use]
pub fn subject(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.process_states")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Running,
    Starting,
    Stopped,
    Failed,
    /// It ended by itself, and systemd or Docker is about to start it again.
    Restarting,
}

/// One Process as the node saw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observed {
    pub process: u64,
    /// The Instance it is in. The Hub takes what an Instance says only of that Instance's own Processes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<u64>,
    pub state: State,
    /// Since when it is in this state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<DateTime<Utc>>,
    /// How often it was started again by itself since Orbit started it last.
    pub restarts: u64,
    /// How it ended last, while it does not run. A signal is 128 and its number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// The CPU time that it used since the look before, in thousandths of one core.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_millis: Option<u64>,
    /// The memory in use that cannot be reclaimed easily.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
}

/// A Process and the Instance it is in.
pub type Key = (Option<u64>, u64);

impl Observed {
    #[must_use]
    pub const fn key(&self) -> Key {
        (self.instance, self.process)
    }
}

/// One look of a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// The run of the agent that [`Self::seq`] counts in.
    pub run: Uuid,
    pub seq: u64,
    /// The report that this one continues. None has everything in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<u64>,
    pub looked_at: DateTime<Utc>,
    pub changed: Vec<Observed>,
    /// What the node saw before and does not see now: removed, or in an Instance that sleeps.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gone: Vec<Key>,
}

/// The Hub's answer to a [`Report`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    /// False when the Hub does not hold what the report continues: it needs everything.
    pub ok: bool,
}
