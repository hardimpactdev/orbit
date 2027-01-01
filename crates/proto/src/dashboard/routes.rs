//! The question about the requests to Routes ([`crate::rpc::kind::METRICS_ROUTES`]): how many there were over time and how many of
//! them failed, for all Routes that a caller reaches and for each domain.
//!
//! It has the clock, the buckets and the counts of the Dashboard's question, and the same node answers it. The Hub adds which
//! Routes the caller reaches, and for each where a visitor arrives ([`Route::places`]). The node does all the arithmetic.
//!
//! An answer is failed when its code is 500 or more.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{Compared, Count, Metric, Period, Reason, Series, Window};

/// The most Routes of a question. One that reaches more is not asked, and its answer is [`Reason::TooLarge`].
pub const MAX_ROUTES: usize = 1000;

/// The most domains an answer has: those with most failures first.
pub const MAX_DOMAINS: usize = 50;

/// The group of [`Metric::Requests`] that has all of them.
pub const TOTAL: &str = "total";

/// The group of [`Metric::Requests`] that has those with a failed answer.
pub const FAILED: &str = "failed";

/// A Route that a caller reaches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub id: i64,
    /// Its domain now. Caddy counts by it.
    pub domain: String,
    /// The names of the nodes that a request passes now, the one that a visitor reaches first at the front. Each of them counts
    /// the request, so in each hour the first one that counted anything stands for all.
    pub places: Vec<String>,
    /// When the Hub added it. What its domain counted before was another Route's.
    pub since: DateTime<Utc>,
}

/// What is asked about Routes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    /// All that the caller reaches, each domain once. One that another of them forwards to is not here: that one counts its
    /// requests.
    pub routes: Vec<Route>,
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

/// The requests to one domain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DomainRequests {
    /// The one of its [`Route`].
    pub id: i64,
    pub requests: Compared,
    /// Those of them with a failed answer.
    pub failed: Compared,
}

/// The domains behind the requests.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Domains {
    /// At most [`MAX_DOMAINS`] of [`Query::routes`]: those with most failures in the current window first, then those with most
    /// requests. One without requests is there with zero, and one that is not measured with a gap.
    pub found: Vec<DomainRequests>,
    /// Whether [`Query::routes`] has more of them.
    pub more: bool,
    /// Why the requests, the failures or both could not be read. When only the failures could not, [`Self::found`] has the requests,
    /// and a gap with the reason for the failures.
    pub reasons: BTreeSet<Reason>,
}

/// The answer to a [`Query`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub period: Period,
    pub current: Window,
    pub previous: Window,
    /// The last scrape of a machine that serves one of the Routes, before the current window ends. `None` when there was none in
    /// the five minutes before.
    pub newest_scrape: Option<DateTime<Utc>>,
    /// [`Metric::Requests`] in all of its groups, over all Routes. Empty without any Route.
    pub series: Vec<Series>,
    pub domains: Domains,
}

impl Reply {
    /// The answer to `query` with these `domains`, whose spans `count` finds by group.
    #[must_use]
    pub fn build(
        query: &Query,
        newest_scrape: Option<DateTime<Utc>>,
        domains: Domains,
        count: impl Fn(&str, Window) -> Count,
    ) -> Self {
        let groups = if query.routes.is_empty() {
            &[]
        } else {
            Metric::Requests.groups()
        };
        let series = groups.iter().map(|group| {
            let own = |window| count(group, window);
            Series::over(query.period, query.end, Metric::Requests, group, own)
        });
        Self {
            period: query.period,
            current: query.current(),
            previous: query.previous(),
            newest_scrape,
            series: series.collect(),
            domains,
        }
    }

    /// The answer to `query` when nothing could be read: every bucket is there, as a gap. Without any Route nothing is missing.
    #[must_use]
    pub fn gap(query: &Query, reason: Reason) -> Self {
        let missed = (!query.routes.is_empty()).then_some(reason);
        let domains = Domains {
            reasons: missed.into_iter().collect(),
            ..Domains::default()
        };
        Self::build(query, None, domains, |_, _| {
            Count::new(None, BTreeSet::from([reason]))
        })
    }

    /// Every count of it, in both windows. Whoever says how much of the answer is known looks at these and at
    /// [`Domains::reasons`].
    pub fn counts(&self) -> impl Iterator<Item = &Count> {
        let domains = self.domains.found.iter();
        let domains = domains.flat_map(|one| [&one.requests, &one.failed]);
        let domains = domains.flat_map(Compared::counts);
        self.series.iter().flat_map(Series::counts).chain(domains)
    }

    /// Why this is no answer to `query`, if so: it has more than one may have, is about something else, or contradicts itself.
    #[must_use]
    pub fn fault(&self, query: &Query) -> Option<Reason> {
        let expected = Self::gap(query, Reason::Unavailable);
        let size = |reply: &Self| {
            let buckets = reply.series.iter();
            let buckets = buckets.map(|one| one.buckets.len() + one.earlier.len());
            (reply.series.len(), buckets.sum::<usize>())
        };
        let ((series, buckets), (most_series, most_buckets)) = (size(self), size(&expected));
        let Domains {
            found,
            more,
            reasons,
        } = &self.domains;
        if series > most_series || buckets > most_buckets || found.len() > MAX_DOMAINS {
            return Some(Reason::TooLarge);
        }
        let same = (self.period, self.current, self.previous)
            == (expected.period, expected.current, expected.previous)
            && self
                .series
                .iter()
                .map(Series::shape)
                .eq(expected.series.iter().map(Series::shape));
        let reached: BTreeSet<_> = query.routes.iter().map(|one| one.id).collect();
        let own: BTreeSet<_> = found.iter().map(|one| one.id).collect();
        // Every Route is listed while there is room, unless the requests could not be read at all.
        let all =
            found.len() == reached.len().min(MAX_DOMAINS) && *more == (reached.len() > MAX_DOMAINS);
        let none = found.is_empty() && !more && !reasons.is_empty();
        let sound = self.series.iter().all(Series::sound)
            && own.len() == found.len()
            && own.is_subset(&reached)
            && (all || none)
            && (reasons.is_empty() || !reached.is_empty())
            && found.iter().all(|one| {
                one.requests.sound(Metric::Requests) && one.failed.sound(Metric::Requests)
            });
        (!same || !sound).then_some(Reason::Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::{super::Change, *};

    fn query(routes: i64) -> Query {
        Query {
            routes: (1..=routes)
                .map(|id| Route {
                    id,
                    domain: format!("site-{id}.example"),
                    places: vec!["edge".into()],
                    since: DateTime::UNIX_EPOCH,
                })
                .collect(),
            end: "2026-12-30T10:42:05Z".parse().unwrap(),
            period: Period::Week,
        }
    }

    fn whole(value: f64) -> Count {
        Count::new(Some(value), BTreeSet::new())
    }

    fn domain(id: i64) -> DomainRequests {
        let both = |value| Compared {
            current: whole(value),
            previous: whole(1.0),
            change: Change::between(&whole(1.0), &whole(value)),
        };
        DomainRequests {
            id,
            requests: both(9.0),
            failed: both(2.0),
        }
    }

    fn reply(query: &Query, ids: impl Iterator<Item = i64>, more: bool) -> Reply {
        let domains = Domains {
            found: ids.map(domain).collect(),
            more,
            reasons: BTreeSet::new(),
        };
        Reply::build(query, None, domains, |_, _| whole(1.0))
    }

    /// An answer names each Route that its question reaches once and no other, and says that there are more exactly when there are.
    #[test]
    fn an_answer_about_routes_has_no_more_than_its_question_reaches() {
        let (few, many) = (query(2), query(51));
        let wrong = Some(Reason::Unavailable);
        for (name, asked, reply, fault) in [
            ("all", &few, reply(&few, 1..=2, false), None),
            ("another", &few, reply(&few, 2..=3, false), wrong),
            ("twice", &few, reply(&few, [1, 1].into_iter(), false), wrong),
            ("one is hidden", &few, reply(&few, 1..=1, false), wrong),
            ("more than there are", &few, reply(&few, 1..=2, true), wrong),
            ("fifty of 51", &many, reply(&many, 2..=51, true), None),
            ("silent", &many, reply(&many, 1..=50, false), wrong),
            (
                "too many",
                &many,
                reply(&many, 1..=51, false),
                Some(Reason::TooLarge),
            ),
        ] {
            assert_eq!(reply.fault(asked), fault, "{name}");
        }
        let mut longer = reply(&few, 1..=2, false);
        let buckets = longer.series[0].buckets.clone();
        longer.series[0].buckets.extend(buckets);
        assert_eq!(longer.fault(&few), Some(Reason::TooLarge));
        let mut zero = reply(&few, 1..=2, false);
        zero.domains.found[0].failed.current.value = None;
        assert_eq!(zero.fault(&few), wrong, "a gap without a reason");
    }

    /// One without any Route asks for nothing, so its answer has neither series nor domains and misses nothing.
    #[test]
    fn a_question_without_routes_misses_nothing() {
        let (none, some) = (query(0), query(2));
        let gap = Reply::gap(&none, Reason::TimedOut);
        assert_eq!((gap.series.len(), gap.counts().count()), (0, 0));
        assert_eq!(gap.domains, Domains::default());
        assert_eq!(gap.fault(&none), None);
        let gap = Reply::gap(&some, Reason::TimedOut);
        assert_eq!(gap.fault(&some), None);
        assert_eq!(gap.series[0].buckets.len(), 56);
        assert_eq!(gap.domains.reasons, BTreeSet::from([Reason::TimedOut]));
        assert!(gap.counts().all(|one| one.value.is_none()));
        assert!(reply(&some, 1..=2, false).fault(&none).is_some());
    }

    /// Most of a window is enough to compare it. What was observed stands for all.
    #[test]
    fn shares_compare_when_most_of_each_window_was_observed() {
        let change = Change::between_shares((95.0, 0.95), (220.0, 1.0)).unwrap();
        assert!((change.difference - 120.0).abs() < 1e-9);
        assert_eq!(
            Change::between_shares((95.0, 0.94), (220.0, 1.0)),
            None,
            "too little of the previous window"
        );
        assert_eq!(Change::between_shares((95.0, 1.0), (220.0, 0.5)), None);
    }
}
