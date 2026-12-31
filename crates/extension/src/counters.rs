//! The Hub's durable event counters: what Tasks counts when a task merges, is reviewed, ends or goes live, and what Metrics
//! reads to expose them all.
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

/// What a review of a task decided. One that could not be done decided nothing and is not counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the counters have one series for each verdict"
)]
pub enum ReviewVerdict {
    /// The commit is good.
    Approved,
    /// The commit needs changes.
    ChangesRequested,
}

impl ReviewVerdict {
    /// Every verdict.
    pub const ALL: [Self; 2] = [Self::Approved, Self::ChangesRequested];

    /// The value of the `verdict` label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::ChangesRequested => "changes_requested",
        }
    }
}

/// Up to which event the time since the start of a task is measured. A merged task has a time for each of them, and they
/// can be days apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the counters have one histogram for each event"
)]
pub enum CycleEnd {
    /// Its pull request merged.
    Merge,
    /// It ended completed.
    Completion,
}

impl CycleEnd {
    /// Every event.
    pub const ALL: [Self; 2] = [Self::Merge, Self::Completion];

    /// The value of the `until` label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Completion => "completion",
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
    /// The milliseconds from its start to its end, when it is completed and both are known in that order.
    pub cycle_ms: Option<u64>,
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

/// How many finite buckets a histogram has.
pub const BOUNDS: usize = 12;

/// The upper bounds of a histogram's buckets, in milliseconds.
pub type Bounds = [u32; BOUNDS];

const fn seconds(mut bounds: Bounds) -> Bounds {
    let mut i = 0;
    while i < BOUNDS {
        bounds[i] *= 1000;
        i += 1;
    }
    bounds
}

/// The bounds of [`EventCounters::durations`]: a second to 2 hours.
pub const OPERATION_BOUNDS: Bounds =
    seconds([1, 5, 15, 30, 60, 120, 300, 600, 1200, 1800, 3600, 7200]);

/// The bounds of [`EventCounters::cycles`]: 5 minutes to 7 days.
pub const CYCLE_BOUNDS: Bounds = seconds([
    300, 900, 1800, 3600, 7200, 14_400, 28_800, 43_200, 86_400, 172_800, 345_600, 604_800,
]);

/// The bounds of [`EventCounters::deliveries`]: a minute to 30 days.
pub const DELIVERY_BOUNDS: Bounds = seconds([
    60, 180, 300, 600, 1200, 3600, 7200, 21_600, 86_400, 259_200, 604_800, 2_592_000,
]);

/// The bounds of [`EventCounters::command_durations`]: a millisecond to a minute.
pub const COMMAND_BOUNDS: Bounds = [1, 5, 10, 25, 50, 100, 250, 500, 1000, 5000, 15_000, 60_000];

/// The bounds of [`EventCounters::schedule_durations`]: a second to 6 hours.
pub const SCHEDULE_BOUNDS: Bounds =
    seconds([1, 5, 15, 30, 60, 300, 600, 1800, 3600, 7200, 14_400, 21_600]);

/// The value of the `le` label of a bound: its seconds.
#[must_use]
pub fn bound_label(milliseconds: u32) -> String {
    (f64::from(milliseconds) / 1000.0).to_string()
}

/// One histogram of durations.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_structs,
    reason = "Metrics renders every part of the histogram"
)]
pub struct Durations<const LABELS: usize> {
    /// The label values, in the order the field of [`EventCounters`] documents.
    pub labels: [String; LABELS],
    /// Observations up to each bound, and then of every length. Each count includes the ones before it.
    pub cumulative: [u64; BOUNDS + 1],
    /// The sum of the observations.
    pub sum_ms: u64,
    /// Where the histogram started.
    pub baseline: Baseline,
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
    pub durations: Vec<Durations<1>>,
    /// Finished production deploys by Project ID and result.
    pub deploys: Vec<Series<2>>,
    /// The time from a merge to the finish of the first production release that has it, by Project ID. Only a merge whose
    /// first release is known counts, once.
    pub deliveries: Vec<Durations<1>>,
    /// Ended top-level tasks by Project ID and result.
    pub tasks: Vec<Series<2>>,
    /// Merged top-level tasks by Project ID.
    pub merges: Vec<Series<1>>,
    /// Reviews that gave a verdict, by Project ID and [`ReviewVerdict`].
    pub reviews: Vec<Series<2>>,
    /// Times that a top-level task needed attention, by Project ID and reason.
    pub attention: Vec<Series<2>>,
    /// The time from the start of a task, by Project ID and [`CycleEnd`].
    pub cycles: Vec<Durations<2>>,
    /// Final task tokens by provider, model and type.
    pub tokens: Vec<Series<3>>,
    /// Final task tokens without a known model, by type.
    pub unattributed: Vec<Series<1>>,
    /// Recorded commands by command, caller and status. The caller is a node, the Hub itself or unknown.
    pub commands: Vec<Series<3>>,
    /// Failed commands by command and error code.
    pub command_errors: Vec<Series<2>>,
    /// How long the same commands took, by command.
    pub command_durations: Vec<Durations<1>>,
    /// Ended runs by ID of the Schedule, or of the Project schedule whose run the Hub started, and status.
    pub schedule_runs: Vec<Series<2>>,
    /// The time from the start of such a run to its end, by the same ID. A run without a known start has none.
    pub schedule_durations: Vec<Durations<1>>,
}
