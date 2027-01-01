//! The question about the database servers ([`crate::rpc::kind::METRICS_DATABASES`]): how full each was with connections over time,
//! and how many queries were slow, in all and by database.
//!
//! It has the clock, the buckets and the counts of the Dashboard's question, and the same node answers it from what the agents
//! measured. The Hub adds which servers and databases the caller reaches.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{
    Compared, Count, Metric, Period, Reason, Series, Window, misfit,
    runs::{List, Listed, MAX_LISTED},
};

/// From how many seconds on a query is slow.
pub const SLOW_SECONDS: u32 = 1;

/// The most servers of a question. One that reaches more is not asked, and its answer is [`Reason::TooLarge`].
pub const MAX_SERVERS: usize = 200;

/// The most databases of a question, likewise.
pub const MAX_DATABASES: usize = 1000;

/// The group of [`Metric::DatabaseConnections`].
pub const USED: &str = "used";

/// A database server that a caller reaches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    pub id: i64,
    /// The name of the node that it runs on.
    pub node: String,
    /// When the Hub added it. An hour before that misses nothing of it.
    pub since: DateTime<Utc>,
}

/// A database on one of the [`Query::servers`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Database {
    pub id: i64,
    /// The one of its [`Server`].
    pub server: i64,
    pub since: DateTime<Utc>,
}

/// What is asked about database servers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    /// All that the caller reaches.
    pub servers: Vec<Server>,
    /// Every recorded database on these.
    pub databases: Vec<Database>,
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

    /// Why no node may answer this, if so.
    #[must_use]
    pub fn refused(&self) -> Option<Reason> {
        let large = self.servers.len() > MAX_SERVERS || self.databases.len() > MAX_DATABASES;
        large.then_some(Reason::TooLarge)
    }
}

/// The highest share of its connections that a server used in one minute of the current window.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Highest {
    pub value: f64,
    pub at: DateTime<Utc>,
}

/// How one server was used.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerUse {
    pub id: i64,
    /// [`Metric::DatabaseConnections`]. A window has the mean of its hours.
    pub connections: Series,
    /// `None` when no minute of the window was measured.
    pub highest: Option<Highest>,
    /// How many connections it takes, as it last said in the current window.
    pub limit: Option<f64>,
    /// Its part of [`Metric::SlowQueries`].
    pub slow_queries: Compared,
}

/// How one database was used.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DatabaseUse {
    pub id: i64,
    /// Its part of [`Metric::SlowQueries`].
    pub slow_queries: Compared,
}

impl Listed for ServerUse {
    fn name(&self) -> String {
        self.id.to_string()
    }

    fn numbers(&self) -> Vec<(Metric, &Compared)> {
        vec![(Metric::SlowQueries, &self.slow_queries)]
    }

    fn details(&self) -> Vec<&Count> {
        self.connections.counts().collect()
    }
}

impl Listed for DatabaseUse {
    fn name(&self) -> String {
        self.id.to_string()
    }

    fn numbers(&self) -> Vec<(Metric, &Compared)> {
        vec![(Metric::SlowQueries, &self.slow_queries)]
    }
}

/// The answer to a [`Query`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub period: Period,
    pub current: Window,
    pub previous: Window,
    /// The last scrape of what was measured of one of the servers, before the current window ends. `None` when there was none in
    /// the five minutes before.
    pub newest_scrape: Option<DateTime<Utc>>,
    /// [`Metric::SlowQueries`] over all servers. Empty without any.
    pub series: Vec<Series>,
    /// At most [`MAX_LISTED`] of [`Query::servers`]: those that were fullest in the current window first. One that was not measured
    /// comes last.
    pub servers: List<ServerUse>,
    /// At most [`MAX_LISTED`] of [`Query::databases`]: those with most slow queries in the current window first, then the older
    /// ones. One without any is there with zero, and one that was not measured comes last with a gap.
    pub databases: List<DatabaseUse>,
}

impl Reply {
    /// The answer to `query` with these lists, for which `count` finds the slow queries of a span.
    #[must_use]
    pub fn build(
        query: &Query,
        newest_scrape: Option<DateTime<Utc>>,
        servers: List<ServerUse>,
        databases: List<DatabaseUse>,
        count: impl Fn(Window) -> Count,
    ) -> Self {
        let metric = Metric::SlowQueries;
        let groups = metric.groups().iter().filter(|_| !query.servers.is_empty());
        let series =
            groups.map(|group| Series::over(query.period, query.end, metric, group, &count));
        Self {
            period: query.period,
            current: query.current(),
            previous: query.previous(),
            newest_scrape,
            series: series.collect(),
            servers,
            databases,
        }
    }

    /// The series of the connections of one server of `query`, whose spans `count` finds.
    #[must_use]
    pub fn connections(query: &Query, count: impl Fn(Window) -> Count) -> Series {
        let metric = Metric::DatabaseConnections;
        Series::over(query.period, query.end, metric, USED, count)
    }

    /// The answer to `query` when nothing could be read: every bucket is there, as a gap. Without any server nothing is missing.
    #[must_use]
    pub fn gap(query: &Query, reason: Reason) -> Self {
        let missed = |none: bool| (!none).then_some(reason);
        let servers = List::gap(missed(query.servers.is_empty()));
        let databases = List::gap(missed(query.databases.is_empty()));
        Self::build(query, None, servers, databases, |_| {
            Count::new(None, BTreeSet::from([reason]))
        })
    }

    /// Every count of it, in both windows. Whoever says how much of the answer is known looks at these and at the reasons of both
    /// lists.
    pub fn counts(&self) -> impl Iterator<Item = &Count> {
        let lists = [self.servers.counts(), self.databases.counts()].concat();
        self.series.iter().flat_map(Series::counts).chain(lists)
    }

    /// Why this is no answer to `query`, if so: it has more than one may have, is about something else, or contradicts itself.
    #[must_use]
    pub fn fault(&self, query: &Query) -> Option<Reason> {
        let expected = Self::gap(query, Reason::Unavailable);
        if self.servers.found.len().max(self.databases.found.len()) > MAX_LISTED {
            return Some(Reason::TooLarge);
        }
        let same = (self.period, self.current, self.previous)
            == (expected.period, expected.current, expected.previous);
        let servers = query.servers.iter().map(|one| one.id).collect();
        let databases = query.databases.iter().map(|one| one.id).collect();
        let complete = reaches(&self.servers, |one| one.id, &servers)
            && reaches(&self.databases, |one| one.id, &databases);
        let shape = Self::connections(query, |_| {
            Count::new(None, BTreeSet::from([Reason::Unavailable]))
        });
        let sound = self.servers.found.iter().all(|one| {
            let highest = one.highest.iter().map(|highest| highest.value);
            misfit(
                std::slice::from_ref(&one.connections),
                std::slice::from_ref(&shape),
            )
            .is_none()
                && highest.chain(one.limit).all(|n| n.is_finite() && n >= 0.0)
        });
        misfit(&self.series, &expected.series)
            .or((!same || !complete || !sound).then_some(Reason::Unavailable))
    }
}

/// Whether `list` has each of `reached` while there is room, and no other. One that could not be read at all has none.
fn reaches<T: Listed>(list: &List<T>, id: impl Fn(&T) -> i64, reached: &BTreeSet<i64>) -> bool {
    let all = list.found.len() == reached.len().min(MAX_LISTED)
        && list.more == (reached.len() > MAX_LISTED);
    let none = list.found.is_empty() && !list.more && !list.reasons.is_empty();
    list.sound()
        && list.found.iter().all(|one| reached.contains(&id(one)))
        && (all || none)
        && (list.reasons.is_empty() || !reached.is_empty())
}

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

    fn query(servers: i64, databases: i64) -> Query {
        let since = DateTime::UNIX_EPOCH;
        let node = || "database-1".to_owned();
        Query {
            servers: (1..=servers)
                .map(|id| Server {
                    id,
                    node: node(),
                    since,
                })
                .collect(),
            databases: (1..=databases)
                .map(|id| Database {
                    id,
                    server: 1,
                    since,
                })
                .collect(),
            end: "2026-12-30T10:42:05Z".parse().unwrap(),
            period: Period::Week,
        }
    }

    fn list<T>(found: Vec<T>, more: bool) -> List<T> {
        List {
            found,
            more,
            reasons: BTreeSet::new(),
        }
    }

    fn reply(
        query: &Query,
        servers: impl IntoIterator<Item = i64>,
        databases: impl IntoIterator<Item = i64>,
        more: bool,
    ) -> Reply {
        let servers = servers.into_iter().map(|id| ServerUse {
            id,
            connections: Reply::connections(query, |_| whole(0.5)),
            highest: Some(Highest {
                value: 0.9,
                at: query.end,
            }),
            limit: Some(100.0),
            slow_queries: both(3.0),
        });
        let databases = databases.into_iter().map(|id| DatabaseUse {
            id,
            slow_queries: both(3.0),
        });
        let (servers, databases) = (servers.collect(), databases.collect());
        let (servers, databases) = (list(servers, false), list(databases, more));
        Reply::build(query, None, servers, databases, |_| whole(1.0))
    }

    /// An answer names each server and database that its question reaches once and no other, and says that there are more exactly
    /// when there are.
    #[test]
    fn an_answer_about_databases_has_no_more_than_its_question_reaches() {
        let (few, many) = (query(1, 2), query(1, 51));
        let wrong = Some(Reason::Unavailable);
        for (name, asked, reply, fault) in [
            ("all", &few, reply(&few, [1], 1..=2, false), None),
            (
                "another server",
                &few,
                reply(&few, [2], 1..=2, false),
                wrong,
            ),
            (
                "another database",
                &few,
                reply(&few, [1], 2..=3, false),
                wrong,
            ),
            ("twice", &few, reply(&few, [1], [1, 1], false), wrong),
            ("one is hidden", &few, reply(&few, [1], [1], false), wrong),
            (
                "more than there are",
                &few,
                reply(&few, [1], 1..=2, true),
                wrong,
            ),
            ("fifty of 51", &many, reply(&many, [1], 2..=51, true), None),
            ("silent", &many, reply(&many, [1], 1..=50, false), wrong),
            (
                "too many",
                &many,
                reply(&many, [1], 1..=51, false),
                Some(Reason::TooLarge),
            ),
        ] {
            assert_eq!(reply.fault(asked), fault, "{name}");
        }
        let mut other = reply(&few, [1], 1..=2, false);
        other.servers.found[0].connections.buckets.pop();
        assert_eq!(other.fault(&few), wrong, "a bucket is missing");
        let mut zero = reply(&few, [1], 1..=2, false);
        zero.servers.found[0].connections.current.value = None;
        assert_eq!(zero.fault(&few), wrong, "a gap without a reason");
        let mut endless = reply(&few, [1], 1..=2, false);
        endless.servers.found[0].limit = Some(f64::NAN);
        assert_eq!(endless.fault(&few), wrong, "no number");
    }

    /// Whoever reaches no server asks for nothing. A server without a database misses none.
    #[test]
    fn a_question_without_servers_misses_nothing() {
        let (none, empty, some) = (query(0, 0), query(1, 0), query(1, 2));
        let gap = Reply::gap(&none, Reason::TimedOut);
        assert_eq!((gap.series.len(), gap.counts().count()), (0, 0));
        assert!(gap.servers.reasons.is_empty() && gap.databases.reasons.is_empty());
        assert_eq!(gap.fault(&none), None);
        let gap = Reply::gap(&empty, Reason::TimedOut);
        assert_eq!(gap.servers.reasons, BTreeSet::from([Reason::TimedOut]));
        assert_eq!((gap.databases.reasons.len(), gap.fault(&empty)), (0, None));
        let gap = Reply::gap(&some, Reason::TimedOut);
        assert_eq!((gap.fault(&some), gap.series[0].buckets.len()), (None, 56));
        assert!(gap.counts().all(|one| one.value.is_none()));
        assert_eq!(query(200, 1000).refused(), None);
        assert_eq!(query(201, 0).refused(), Some(Reason::TooLarge));
        assert_eq!(query(1, 1001).refused(), Some(Reason::TooLarge));
    }
}
