//! The question about what ran ([`crate::rpc::kind::METRICS_RUNS`]): either the commands that the Hub recorded, or the runs of
//! schedules. How many there were over time, how many of them failed and how long they took, and the same by name.
//!
//! It has the clock, the buckets and the counts of the Dashboard's question, and the same node answers it from the Hub's counters.
//! The Hub decides who may ask about commands, and which schedules a caller reaches.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Compared, Count, Metric, Period, Reason, Series, Window, misfit, routes};
use crate::metrics::is_label;

/// The most commands, callers or schedules that a list has: those with most failures first.
pub const MAX_LISTED: usize = 50;

/// The most error codes of one command: the most frequent ones.
pub const MAX_ERRORS: usize = 5;

/// The most schedules of a question. The Hub counts no more of them apart.
pub const MAX_SCHEDULES: usize = 128;

/// What commands are counted by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum By {
    Command,
    /// The node that called, `orbit` for the Hub itself, or `unknown`.
    Caller,
}

/// The one command or caller that the series are about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Only {
    pub by: By,
    pub name: String,
}

/// What is asked about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum About {
    /// Every command of every caller. [`Only`] narrows the series, and leaves the lists.
    Activity { only: Option<Only> },
    /// The runs of schedules.
    Schedules {
        /// Whether the series have all runs, also those of schedules that are gone. Otherwise they have those of `ids`.
        fleet: bool,
        /// The schedules that the caller reaches. No other one is listed.
        ids: Vec<Uuid>,
    },
}

/// A question about what ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    pub about: About,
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

    /// The metrics of an answer, in their order. Nobody counts how long the commands of a caller took, and whoever reaches no
    /// schedule asks for nothing.
    #[must_use]
    pub fn metrics(&self) -> &'static [Metric] {
        match &self.about {
            About::Activity {
                only: Some(Only { by: By::Caller, .. }),
            } => &[Metric::Commands],
            About::Activity { .. } => &[Metric::Commands, Metric::CommandSeconds],
            About::Schedules { fleet: false, ids } if ids.is_empty() => &[],
            About::Schedules { .. } => &[Metric::ScheduleRuns, Metric::ScheduleRunSeconds],
        }
    }

    /// Why no node may answer this, if so.
    #[must_use]
    pub fn refused(&self) -> Option<Reason> {
        match &self.about {
            About::Activity { only: Some(only) } if !is_label(&only.name) => {
                Some(Reason::Unavailable)
            }
            About::Schedules { ids, .. } if ids.len() > MAX_SCHEDULES => Some(Reason::TooLarge),
            _ => None,
        }
    }
}

/// How often a command failed with one code in the current window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorCount {
    pub code: String,
    pub count: Count,
}

/// The caller for whom a command failed most often in the current window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallerFailures {
    pub caller: String,
    pub count: Count,
}

/// How one command went.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandResults {
    /// As `activity:list` has it, or `other` for all that came after the first ones that the Hub keeps apart.
    pub name: String,
    pub finished: Compared,
    pub failed: Compared,
    /// The median of its seconds.
    pub p50: Compared,
    /// The 95th percentile.
    pub p95: Compared,
    /// Its most frequent codes, at most [`MAX_ERRORS`]. `None` when they could not be read.
    pub errors: Option<Vec<ErrorCount>>,
    /// `None` without a failure, and when it could not be read.
    pub most_failures: Option<CallerFailures>,
}

/// How the commands of one caller went.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallerResults {
    /// The name of the node then, `orbit`, `unknown` or `other`.
    pub name: String,
    pub finished: Compared,
    pub failed: Compared,
}

/// How the runs of one schedule went.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduleResults {
    pub id: Uuid,
    pub finished: Compared,
    pub failed: Compared,
    /// The seconds of its longest run, as in [`Metric::ScheduleRunSeconds`].
    pub longest: Compared,
}

/// One of a [`List`].
pub trait Listed {
    /// What no other one of the list has.
    fn name(&self) -> String;
    /// Its numbers in both windows, and the metric that each is a part of.
    fn numbers(&self) -> Vec<(Metric, &Compared)>;
    /// Those of the current window alone.
    fn details(&self) -> Vec<&Count> {
        Vec::new()
    }
}

impl Listed for CommandResults {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn numbers(&self) -> Vec<(Metric, &Compared)> {
        vec![
            (Metric::Commands, &self.finished),
            (Metric::Commands, &self.failed),
            (Metric::CommandSeconds, &self.p50),
            (Metric::CommandSeconds, &self.p95),
        ]
    }

    fn details(&self) -> Vec<&Count> {
        let errors = self.errors.iter().flatten().map(|one| &one.count);
        let caller = self.most_failures.iter().map(|one| &one.count);
        errors.chain(caller).collect()
    }
}

impl Listed for CallerResults {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn numbers(&self) -> Vec<(Metric, &Compared)> {
        vec![
            (Metric::Commands, &self.finished),
            (Metric::Commands, &self.failed),
        ]
    }
}

impl Listed for ScheduleResults {
    fn name(&self) -> String {
        self.id.to_string()
    }

    fn numbers(&self) -> Vec<(Metric, &Compared)> {
        vec![
            (Metric::ScheduleRuns, &self.finished),
            (Metric::ScheduleRuns, &self.failed),
            (Metric::ScheduleRunSeconds, &self.longest),
        ]
    }
}

/// Those that ran in either window, by name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct List<T> {
    /// At most [`MAX_LISTED`]: those with most failures in the current window first, of these the slowest, and then those that
    /// ran most.
    pub found: Vec<T>,
    /// Whether the question reaches more of them.
    pub more: bool,
    /// Why some of the numbers could not be read. [`Self::found`] has the others.
    pub reasons: BTreeSet<Reason>,
}

impl<T> List<T> {
    /// A list that could not be read, because of `reason`.
    pub(super) fn gap(reason: Option<Reason>) -> Self {
        Self {
            found: Vec::new(),
            more: false,
            reasons: reason.into_iter().collect(),
        }
    }
}

impl<T: Listed> List<T> {
    pub(super) fn counts(&self) -> Vec<&Count> {
        let all = self.found.iter().flat_map(|one| {
            let both = one.numbers().into_iter();
            let both = both.flat_map(|(_, both)| both.counts());
            both.chain(one.details())
        });
        all.collect()
    }

    pub(super) fn sound(&self) -> bool {
        let names: BTreeSet<_> = self.found.iter().map(Listed::name).collect();
        names.len() == self.found.len()
            && (!self.more || self.found.len() == MAX_LISTED)
            && self.found.iter().all(|one| {
                let mut numbers = one.numbers().into_iter();
                numbers.all(|(metric, both)| both.sound(metric))
                    && one.details().into_iter().all(Count::sound)
            })
    }
}

/// The lists of an answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Lists {
    Activity {
        commands: List<CommandResults>,
        callers: List<CallerResults>,
    },
    Schedules {
        schedules: List<ScheduleResults>,
    },
}

impl Lists {
    fn gap(query: &Query, reason: Reason) -> Self {
        let missed = (!query.metrics().is_empty()).then_some(reason);
        match query.about {
            About::Activity { .. } => Self::Activity {
                commands: List::gap(missed),
                callers: List::gap(missed),
            },
            About::Schedules { .. } => Self::Schedules {
                schedules: List::gap(missed),
            },
        }
    }

    fn counts(&self) -> Vec<&Count> {
        match self {
            Self::Activity { commands, callers } => [commands.counts(), callers.counts()].concat(),
            Self::Schedules { schedules } => schedules.counts(),
        }
    }

    /// Why numbers of a list could not be read.
    #[must_use]
    pub fn reasons(&self) -> BTreeSet<Reason> {
        match self {
            Self::Activity { commands, callers } => &commands.reasons | &callers.reasons,
            Self::Schedules { schedules } => schedules.reasons.clone(),
        }
    }

    fn large(&self) -> bool {
        match self {
            Self::Activity { commands, callers } => {
                let errors = commands.found.iter().filter_map(|one| one.errors.as_ref());
                commands.found.len().max(callers.found.len()) > MAX_LISTED
                    || errors.into_iter().any(|all| all.len() > MAX_ERRORS)
            }
            Self::Schedules { schedules } => schedules.found.len() > MAX_LISTED,
        }
    }

    /// Whether these can be the ones that `about` reaches.
    fn sound(&self, about: &About) -> bool {
        match (self, about) {
            (Self::Activity { commands, callers }, About::Activity { .. }) => {
                commands.sound() && callers.sound()
            }
            (Self::Schedules { schedules }, About::Schedules { ids, .. }) => {
                schedules.sound() && schedules.found.iter().all(|one| ids.contains(&one.id))
            }
            _ => false,
        }
    }
}

/// The answer to a [`Query`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub period: Period,
    pub current: Window,
    pub previous: Window,
    /// The last scrape of the counters before the current window ends. `None` when there was none in the five minutes before.
    pub newest_scrape: Option<DateTime<Utc>>,
    /// Every group of every metric, in the order of [`Query::metrics`] and [`Metric::groups`].
    pub series: Vec<Series>,
    pub lists: Lists,
}

impl Reply {
    /// The answer to `query` with these `lists`, whose spans `count` finds by metric and group.
    #[must_use]
    pub fn build(
        query: &Query,
        newest_scrape: Option<DateTime<Utc>>,
        lists: Lists,
        count: impl Fn(Metric, &str, Window) -> Count,
    ) -> Self {
        let metrics = query.metrics().iter();
        let groups =
            metrics.flat_map(|&metric| metric.groups().iter().map(move |one| (metric, *one)));
        let series = groups.map(|(metric, group)| {
            let own = |window| count(metric, group, window);
            Series::over(query.period, query.end, metric, group, own)
        });
        Self {
            period: query.period,
            current: query.current(),
            previous: query.previous(),
            newest_scrape,
            series: series.collect(),
            lists,
        }
    }

    /// The answer to `query` when nothing could be read: every bucket is there, as a gap. Without any schedule nothing is missing.
    #[must_use]
    pub fn gap(query: &Query, reason: Reason) -> Self {
        Self::build(query, None, Lists::gap(query, reason), |_, _, _| {
            Count::new(None, BTreeSet::from([reason]))
        })
    }

    /// Every count of it, in both windows. Whoever says how much of the answer is known looks at these and at
    /// [`Lists::reasons`].
    pub fn counts(&self) -> impl Iterator<Item = &Count> {
        let lists = self.lists.counts();
        self.series.iter().flat_map(Series::counts).chain(lists)
    }

    /// Why this is no answer to `query`, if so: it has more than one may have, is about something else, or contradicts itself.
    #[must_use]
    pub fn fault(&self, query: &Query) -> Option<Reason> {
        let expected = Self::gap(query, Reason::Unavailable);
        if self.lists.large() {
            return Some(Reason::TooLarge);
        }
        let same = (self.period, self.current, self.previous)
            == (expected.period, expected.current, expected.previous);
        let fits = same && self.lists.sound(&query.about);
        misfit(&self.series, &expected.series).or((!fits).then_some(Reason::Unavailable))
    }
}

/// The groups of [`Metric::Commands`] and [`Metric::ScheduleRuns`]: all that finished, and those that failed.
pub(super) const GROUPS: &[&str] = &[routes::TOTAL, routes::FAILED];

#[cfg(test)]
mod tests {
    use super::{super::Change, *};

    fn whole(value: f64) -> Count {
        Count::new(Some(value), BTreeSet::new())
    }

    fn both(value: f64) -> Compared {
        Compared {
            current: whole(value),
            previous: whole(1.0),
            change: Change::between(&whole(1.0), &whole(value)),
        }
    }

    fn query(about: About) -> Query {
        Query {
            about,
            end: "2026-12-30T10:42:05Z".parse().unwrap(),
            period: Period::Week,
        }
    }

    fn activity(only: Option<(By, &str)>) -> Query {
        let only = only.map(|(by, name)| Only {
            by,
            name: name.into(),
        });
        query(About::Activity { only })
    }

    fn command(name: &str, errors: usize) -> CommandResults {
        let errors = (0..errors).map(|at| ErrorCount {
            code: format!("synthetic.code_{at}"),
            count: whole(1.0),
        });
        CommandResults {
            name: name.into(),
            finished: both(4.0),
            failed: both(2.0),
            p50: both(0.2),
            p95: both(0.9),
            errors: Some(errors.collect()),
            most_failures: None,
        }
    }

    fn schedules(query: &Query, ids: impl Iterator<Item = u128>, more: bool) -> Reply {
        let found = ids.map(|id| ScheduleResults {
            id: Uuid::from_u128(id),
            finished: both(4.0),
            failed: both(2.0),
            longest: both(9.0),
        });
        let schedules = List {
            found: found.collect(),
            more,
            reasons: BTreeSet::new(),
        };
        Reply::build(query, None, Lists::Schedules { schedules }, |_, _, _| {
            whole(1.0)
        })
    }

    /// An answer names only schedules of its question, each once, and is about what was asked.
    #[test]
    fn an_answer_about_runs_has_no_more_than_its_question_reaches() {
        let ids = (1..=51).map(Uuid::from_u128).collect();
        let asked = query(About::Schedules { fleet: false, ids });
        let wrong = Some(Reason::Unavailable);
        for (name, reply, fault) in [
            ("some", schedules(&asked, 1..=2, false), None),
            ("another", schedules(&asked, 51..=52, false), wrong),
            ("twice", schedules(&asked, [1, 1].into_iter(), false), wrong),
            ("more, and room", schedules(&asked, 1..=2, true), wrong),
            ("fifty of 51", schedules(&asked, 1..=50, true), None),
            (
                "too many",
                schedules(&asked, 1..=51, false),
                Some(Reason::TooLarge),
            ),
            (
                "commands",
                Reply::gap(&activity(Some((By::Caller, "app-1"))), Reason::TimedOut),
                wrong,
            ),
        ] {
            assert_eq!(reply.fault(&asked), fault, "{name}");
        }
        let mut zero = schedules(&asked, 1..=2, false);
        let Lists::Schedules { schedules: list } = &mut zero.lists else {
            unreachable!()
        };
        list.found[0].longest.current.value = None;
        assert_eq!(zero.fault(&asked), wrong, "a gap without a reason");

        let asked = activity(None);
        let answer = |errors| {
            let commands = List {
                found: vec![command("node:update", errors)],
                more: false,
                reasons: BTreeSet::new(),
            };
            let callers = List::gap(None);
            let lists = Lists::Activity { commands, callers };
            Reply::build(&asked, None, lists, |_, _, _| whole(1.0))
        };
        assert_eq!(answer(MAX_ERRORS).fault(&asked), None);
        let large = Some(Reason::TooLarge);
        assert_eq!(answer(MAX_ERRORS + 1).fault(&asked), large);
    }

    /// Only what somebody counts is asked for, and a name that no label has is no question.
    #[test]
    fn a_question_about_runs_has_the_series_that_are_counted() {
        let gap = |query: &Query| Reply::gap(query, Reason::TimedOut);
        let named = |reply: &Reply| -> Vec<_> {
            let series = reply.series.iter();
            series.map(|one| (one.metric, one.group.clone())).collect()
        };
        let commands = [(Metric::Commands, "total"), (Metric::Commands, "failed")];
        let times = [
            (Metric::CommandSeconds, "p50"),
            (Metric::CommandSeconds, "p95"),
        ];
        let owned = |all: &[(Metric, &str)]| -> Vec<_> {
            all.iter().map(|(m, g)| (*m, (*g).to_owned())).collect()
        };
        for only in [None, Some((By::Command, "node:update"))] {
            let query = activity(only);
            assert_eq!(named(&gap(&query)), owned(&[commands, times].concat()));
            assert_eq!((query.refused(), gap(&query).fault(&query)), (None, None));
        }
        let caller = activity(Some((By::Caller, "app-1")));
        assert_eq!(named(&gap(&caller)), owned(&commands));
        let text = activity(Some((By::Command, "a\"} or up{x=\"")));
        assert_eq!(text.refused(), Some(Reason::Unavailable));

        let about = |fleet, count: u128| {
            let ids = (0..count).map(Uuid::from_u128).collect();
            query(About::Schedules { fleet, ids })
        };
        let none = gap(&about(false, 0));
        assert_eq!((none.series.len(), none.counts().count()), (0, 0));
        assert_eq!(none.lists.reasons(), BTreeSet::new());
        assert_eq!(none.fault(&about(false, 0)), None);
        assert_eq!(gap(&about(true, 0)).series.len(), 3);
        assert_eq!(about(true, 128).refused(), None);
        assert_eq!(about(true, 129).refused(), Some(Reason::TooLarge));
    }
}
