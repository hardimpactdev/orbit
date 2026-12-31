//! The Hub's durable event counters: what Tasks counts when a task ends or its merge goes live, and what Metrics reads to
//! expose them.
//!
//! The Hub owns the counters, the caps on their labels and the epoch they belong to. It counts whether or not an
//! extension is on; a switch only hides series.

use chrono::{DateTime, Utc};

/// The result a top-level task ended with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the counters have one series for each result"
)]
pub enum TaskResult {
    /// Its work is done.
    Completed,
    /// It was cancelled.
    Cancelled,
}

impl TaskResult {
    /// Every result.
    pub const ALL: [Self; 2] = [Self::Completed, Self::Cancelled];

    /// The value of the `result` label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Tokens by type. The types do not overlap, so their sum is every token: input includes cache reads and writes, output
/// includes reasoning, and the provider counted the other two apart for subagents.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_structs,
    reason = "the counters have one series for each type"
)]
pub struct TokenCounts {
    /// Input, with cache reads and writes.
    pub input: u64,
    /// Output, with reasoning.
    pub output: u64,
    /// Input the provider counted apart for subagents.
    pub other_input: u64,
    /// Output the provider counted apart for subagents.
    pub other_output: u64,
}

impl TokenCounts {
    /// The value of the `type` label of each count, in the order of [`Self::values`].
    pub const TYPES: [&'static str; 4] = ["input", "output", "other_input", "other_output"];

    /// The counts in the order of [`Self::TYPES`].
    #[must_use]
    pub const fn values(self) -> [u64; 4] {
        [self.input, self.output, self.other_input, self.other_output]
    }

    /// Adds `other` to each count.
    pub fn add(&mut self, other: Self) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.other_input = self.other_input.saturating_add(other.other_input);
        self.other_output = self.other_output.saturating_add(other.other_output);
    }

    /// What is left of each count without `part`; `None` when `part` has more of one.
    #[must_use]
    pub fn without(self, part: Self) -> Option<Self> {
        Some(Self {
            input: self.input.checked_sub(part.input)?,
            output: self.output.checked_sub(part.output)?,
            other_input: self.other_input.checked_sub(part.other_input)?,
            other_output: self.other_output.checked_sub(part.other_output)?,
        })
    }
}

/// A provider and one of its models, as the provider's own usage names them.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[expect(
    clippy::exhaustive_structs,
    reason = "the pair is the whole label set of a token series"
)]
pub struct ModelLabel {
    /// The provider.
    pub provider: String,
    /// The model.
    pub model: String,
}

/// What Tasks counts when a top-level task first ends.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_structs,
    reason = "Tasks fills in every field when it counts a task"
)]
pub struct EndedTask {
    /// The task's Project.
    pub project_id: i64,
    /// Its first result.
    pub result: TaskResult,
    /// The final tokens of its complete conversations, by the model their usage names.
    pub tokens: Vec<(ModelLabel, TokenCounts)>,
    /// The final tokens of the same conversations that their usage names no model for.
    pub unattributed: TokenCounts,
}

/// Where a series started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_structs,
    reason = "Metrics renders both facts of every series"
)]
pub struct Baseline {
    /// When the series was recorded.
    pub at: DateTime<Utc>,
    /// Whether it stood at zero then. Otherwise its first count recorded it, and no scrape can have seen the zero.
    pub zero: bool,
}

/// One counter: the values of its labels, its value and where it started.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_structs,
    reason = "Metrics renders every field of every series"
)]
pub struct Series<const LABELS: usize> {
    /// The label values, in the order the field of [`EventCounters`] documents.
    pub labels: [String; LABELS],
    /// The count.
    pub value: u64,
    /// Where it started.
    pub baseline: Baseline,
}

/// The upper bounds of the finite buckets of a histogram, in seconds.
pub type Bounds = [u32; 12];

/// How long something took, for one value of a label.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_structs,
    reason = "Metrics renders every part of the histogram"
)]
pub struct Durations {
    /// The label value, as the field of [`EventCounters`] documents.
    pub label: String,
    /// Observations up to each bound of the histogram, and then of every length. Each count includes the ones before it.
    pub cumulative: [u64; Self::OPERATIONS.len() + 1],
    /// The sum of the observations.
    pub sum_ms: u64,
    /// Where the histogram started.
    pub baseline: Baseline,
}

impl Durations {
    /// The bounds of [`EventCounters::durations`]: from a second to two hours.
    pub const OPERATIONS: Bounds = [1, 5, 15, 30, 60, 120, 300, 600, 1200, 1800, 3600, 7200];
    /// The bounds of [`EventCounters::deliveries`]: from a minute to 30 days.
    pub const DELIVERIES: Bounds = [
        60, 180, 300, 600, 1200, 3600, 7200, 21600, 86400, 259_200, 604_800, 2_592_000,
    ];
}

/// Every counter as one read of the database found it, each list in the order of its labels.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_structs,
    reason = "Metrics renders every list, or hides it on purpose"
)]
pub struct EventCounters {
    /// The epoch every counter belongs to. It outlives a restart, and a database restore starts another one.
    pub epoch: String,
    /// When the epoch started.
    pub started_at: DateTime<Utc>,
    /// Finished Operations by kind, node as the Operation recorded it, and status.
    pub operations: Vec<Series<3>>,
    /// The time from an Operation's creation to its finish, by kind.
    pub durations: Vec<Durations>,
    /// Finished production deploys by Project ID and result.
    pub deploys: Vec<Series<2>>,
    /// The time from a merge to the finish of the first production release that has it, by Project ID. Only a merge whose
    /// first release is known counts, once.
    pub deliveries: Vec<Durations>,
    /// Ended top-level tasks by Project ID and result.
    pub tasks: Vec<Series<2>>,
    /// Final task tokens by provider, model and type.
    pub tokens: Vec<Series<3>>,
    /// Final task tokens without a known model, by type.
    pub unattributed: Vec<Series<1>>,
}
