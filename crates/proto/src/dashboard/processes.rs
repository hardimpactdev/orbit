//! The question about Processes over time ([`crate::rpc::kind::METRICS_PROCESSES`]): how often they were started again, and which used
//! most CPU and memory, for all Processes that a caller reaches and for each of them.
//!
//! It has the clock, the buckets and the counts of the Dashboard's question, and the same node answers it. The Hub adds which
//! Processes the caller reaches, and the node reads what their machines measured.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{Compared, Count, Metric, Period, Reason, Series, Window, misfit};

/// The most Processes of a question. One that reaches more is not asked, and its answer is [`Reason::TooLarge`].
pub const MAX_PROCESSES: usize = 1000;

/// The most Processes that an answer lists.
pub const MAX_LISTED: usize = 50;

/// The most Processes that an answer has CPU, or memory, over time of.
pub const MAX_OVER_TIME: usize = 5;

/// A Process that a caller reaches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Process {
    /// The machines measure by it. No other Process ever has it.
    pub id: i64,
    /// The Instance that it runs in. None for one on the node itself.
    pub instance: Option<i64>,
    /// When the Hub added it. Nothing before that is its own.
    pub since: DateTime<Utc>,
}

/// What is asked about Processes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    /// All that the caller reaches.
    pub processes: Vec<Process>,
    /// Where the period ends, to the millisecond.
    pub end: DateTime<Utc>,
    pub period: Period,
}

impl Query {
    /// The current window ([`Period::current`]).
    #[must_use]
    pub fn current(&self) -> Window {
        self.period.current(self.end)
    }

    /// The same window one period earlier ([`Period::previous`]).
    #[must_use]
    pub fn previous(&self) -> Window {
        self.period.previous(self.end)
    }
}

/// The highest that something was in both windows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Highest {
    #[serde(flatten)]
    pub compared: Compared,
    /// The start of the hour in which it was that in the current window. None exactly without a value there.
    pub at: Option<DateTime<Utc>>,
}

/// What one Process did in the whole windows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProcessUse {
    /// The one of its [`Process`].
    pub id: i64,
    /// As in [`Metric::ProcessRestarts`].
    pub restarts: Compared,
    /// As in [`Metric::ProcessCpu`].
    pub cpu: Highest,
    /// As in [`Metric::ProcessMemory`].
    pub memory: Highest,
}

/// The Processes behind the numbers.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Processes {
    /// At most [`MAX_LISTED`] of [`Query::processes`], by the best place that each has among the most restarts, the highest CPU and the
    /// most memory of the current window. One that is not measured is there with gaps, after all others.
    pub found: Vec<ProcessUse>,
    /// Whether [`Query::processes`] has more of them.
    pub more: bool,
    /// Why some of the numbers could not be read. [`Self::found`] has the others.
    pub reasons: BTreeSet<Reason>,
}

/// One Process over time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverTime {
    pub id: i64,
    pub series: Series,
}

/// The answer to a [`Query`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub period: Period,
    pub current: Window,
    pub previous: Window,
    /// The last scrape that had one of the Processes, before the current window ends. None when there was none in the five minutes before.
    pub newest_scrape: Option<DateTime<Utc>>,
    /// [`Metric::ProcessRestarts`] over all Processes. Empty without any.
    pub series: Vec<Series>,
    /// [`Metric::ProcessCpu`] of at most [`MAX_OVER_TIME`] Processes, the one with the highest first.
    pub cpu: Vec<OverTime>,
    /// The same of [`Metric::ProcessMemory`].
    pub memory: Vec<OverTime>,
    pub processes: Processes,
}

impl Reply {
    /// The answer to `query` with these `processes`, and CPU and memory over time of the `leaders` in each. `count` finds the spans
    /// of a metric, for one Process or for all.
    #[must_use]
    pub fn build(
        query: &Query,
        newest_scrape: Option<DateTime<Utc>>,
        processes: Processes,
        leaders: [&[i64]; 2],
        count: impl Fn(Metric, Option<i64>, Window) -> Count,
    ) -> Self {
        let series = |metric: Metric, id| {
            let own = |window| count(metric, id, window);
            Series::over(query.period, query.end, metric, metric.groups()[0], own)
        };
        let over_time = |metric, ids: &[i64]| {
            let ids = ids.iter();
            ids.map(|&id| OverTime {
                id,
                series: series(metric, Some(id)),
            })
            .collect()
        };
        let all = (!query.processes.is_empty()).then(|| series(Metric::ProcessRestarts, None));
        Self {
            period: query.period,
            current: query.current(),
            previous: query.previous(),
            newest_scrape,
            series: all.into_iter().collect(),
            cpu: over_time(Metric::ProcessCpu, leaders[0]),
            memory: over_time(Metric::ProcessMemory, leaders[1]),
            processes,
        }
    }

    /// The answer to `query` when nothing could be read: every bucket is there, as a gap. Without any Process nothing is missing.
    #[must_use]
    pub fn gap(query: &Query, reason: Reason) -> Self {
        let missed = (!query.processes.is_empty()).then_some(reason);
        let processes = Processes {
            reasons: missed.into_iter().collect(),
            ..Processes::default()
        };
        Self::build(query, None, processes, [&[], &[]], |_, _, _| {
            Count::new(None, BTreeSet::from([reason]))
        })
    }

    /// Every count of it, in both windows. Whoever says how much of the answer is known looks at these and at
    /// [`Processes::reasons`].
    pub fn counts(&self) -> impl Iterator<Item = &Count> {
        let found = self.processes.found.iter();
        let found = found.flat_map(|one| [&one.restarts, &one.cpu.compared, &one.memory.compared]);
        let over_time = self.cpu.iter().chain(&self.memory).map(|one| &one.series);
        let series = self.series.iter().chain(over_time);
        let found = found.flat_map(Compared::counts);
        series.flat_map(Series::counts).chain(found)
    }

    /// Why this is no answer to `query`, if so: it has more than one may have, is about something else, or contradicts itself.
    #[must_use]
    pub fn fault(&self, query: &Query) -> Option<Reason> {
        let Processes {
            found,
            more,
            reasons,
        } = &self.processes;
        let most = self.cpu.len().max(self.memory.len());
        if found.len() > MAX_LISTED || most > MAX_OVER_TIME {
            return Some(Reason::TooLarge);
        }
        let ids = |all: &[OverTime]| all.iter().map(|one| one.id).collect::<Vec<_>>();
        let (cpu, memory) = (ids(&self.cpu), ids(&self.memory));
        let gap = |_, _, _| Count::new(None, BTreeSet::from([Reason::Unavailable]));
        let expected = Self::build(query, None, Processes::default(), [&cpu, &memory], gap);
        let over_time = [(&self.cpu, &expected.cpu), (&self.memory, &expected.memory)];
        let pairs = over_time
            .into_iter()
            .flat_map(|(own, expected)| own.iter().zip(expected));
        let mut faults = pairs.filter_map(|(own, expected)| {
            misfit(
                std::slice::from_ref(&own.series),
                std::slice::from_ref(&expected.series),
            )
        });
        if let Some(fault) = misfit(&self.series, &expected.series).or_else(|| faults.next()) {
            return Some(fault);
        }

        let same = (self.period, self.current, self.previous)
            == (expected.period, expected.current, expected.previous);
        let reached: BTreeSet<_> = query.processes.iter().map(|one| one.id).collect();
        let listed: BTreeSet<_> = found.iter().map(|one| one.id).collect();
        let leads = |ids: &[i64]| {
            let own: BTreeSet<_> = ids.iter().copied().collect();
            own.len() == ids.len() && own.is_subset(&listed)
        };
        // Every Process is listed while there is room, unless nothing could be read at all.
        let all =
            found.len() == reached.len().min(MAX_LISTED) && *more == (reached.len() > MAX_LISTED);
        let none = found.is_empty() && !more && !reasons.is_empty();
        let highest = |one: &Highest, metric| {
            one.compared.sound(metric)
                && one.at.is_some() == one.compared.current.value.is_some()
                && one
                    .at
                    .is_none_or(|at| (self.current.start..self.current.end).contains(&at))
        };
        let sound = listed.len() == found.len()
            && listed.is_subset(&reached)
            && (all || none)
            && (reasons.is_empty() || !reached.is_empty())
            && leads(&cpu)
            && leads(&memory)
            && found.iter().all(|one| {
                one.restarts.sound(Metric::ProcessRestarts)
                    && highest(&one.cpu, Metric::ProcessCpu)
                    && highest(&one.memory, Metric::ProcessMemory)
            });
        (!same || !sound).then_some(Reason::Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::{super::Change, *};

    fn query(processes: i64) -> Query {
        let process = |id| Process {
            id,
            instance: None,
            since: DateTime::UNIX_EPOCH,
        };
        Query {
            processes: (1..=processes).map(process).collect(),
            end: "2026-12-30T10:42:05Z".parse().unwrap(),
            period: Period::Week,
        }
    }

    fn whole(value: f64) -> Count {
        Count::new(Some(value), BTreeSet::new())
    }

    fn used(query: &Query, id: i64) -> ProcessUse {
        let both = || Compared {
            current: whole(2.0),
            previous: whole(1.0),
            change: Change::between(&whole(1.0), &whole(2.0)),
        };
        let highest = || Highest {
            compared: both(),
            at: Some(query.current().start),
        };
        ProcessUse {
            id,
            restarts: both(),
            cpu: highest(),
            memory: highest(),
        }
    }

    fn reply(query: &Query, ids: impl Iterator<Item = i64>, more: bool, leaders: &[i64]) -> Reply {
        let processes = Processes {
            found: ids.map(|id| used(query, id)).collect(),
            more,
            reasons: BTreeSet::new(),
        };
        Reply::build(query, None, processes, [leaders, leaders], |_, _, _| {
            whole(1.0)
        })
    }

    /// An answer names each Process that its question reaches once and no other, and says that there are more exactly when there are.
    #[test]
    fn an_answer_about_processes_has_no_more_than_its_question_reaches() {
        let (few, many) = (query(2), query(51));
        let (wrong, large) = (Some(Reason::Unavailable), Some(Reason::TooLarge));
        for (name, asked, reply, fault) in [
            ("all", &few, reply(&few, 1..=2, false, &[2, 1]), None),
            ("another", &few, reply(&few, 2..=3, false, &[]), wrong),
            ("one is hidden", &few, reply(&few, 1..=1, false, &[]), wrong),
            ("no more", &few, reply(&few, 1..=2, true, &[]), wrong),
            ("leads alone", &few, reply(&few, 1..=2, false, &[3]), wrong),
            (
                "leads twice",
                &few,
                reply(&few, 1..=2, false, &[1, 1]),
                wrong,
            ),
            (
                "fifty of 51",
                &many,
                reply(&many, 2..=51, true, &[2, 3, 4, 5, 6]),
                None,
            ),
            ("silent", &many, reply(&many, 1..=50, false, &[]), wrong),
            ("too many", &many, reply(&many, 1..=51, false, &[]), large),
            (
                "six lead",
                &many,
                reply(&many, 1..=50, true, &[1, 2, 3, 4, 5, 6]),
                large,
            ),
        ] {
            assert_eq!(reply.fault(asked), fault, "{name}");
        }
        let mut never = reply(&few, 1..=2, false, &[]);
        never.processes.found[0].cpu.at = None;
        assert_eq!(never.fault(&few), wrong, "a highest at no time");
        let mut other = reply(&few, 1..=2, false, &[1]);
        other.cpu[0].series.metric = Metric::ProcessMemory;
        assert_eq!(other.fault(&few), wrong, "memory as CPU");
    }

    /// One without any Process asks for nothing, so its answer misses nothing.
    #[test]
    fn a_question_without_processes_misses_nothing() {
        let (none, some) = (query(0), query(2));
        let gap = Reply::gap(&none, Reason::TimedOut);
        assert_eq!((gap.series.len(), gap.counts().count()), (0, 0));
        assert_eq!(
            (gap.fault(&none), &gap.processes),
            (None, &Processes::default())
        );
        let gap = Reply::gap(&some, Reason::TimedOut);
        assert_eq!(gap.fault(&some), None);
        assert_eq!(gap.series[0].buckets.len(), 56);
        assert_eq!(gap.processes.reasons, BTreeSet::from([Reason::TimedOut]));
        // The flattened form of a highest comes back as it was.
        let whole = reply(&some, 1..=2, false, &[1]);
        let text = serde_json::to_string(&whole).unwrap();
        assert_eq!(serde_json::from_str::<Reply>(&text).unwrap(), whole);
    }
}
