//! How the Operations of each kind went ([`OperationKinds`]).
//!
//! The numbers are added up from whole hours by the rules of every other counter. The times are read for a window at once: each
//! kind has a histogram, and all of their buckets in every hour of a month would be too much for one answer. So Prometheus itself
//! adds their hours up, by the same rules: an hour that was not observed costs a window no more than that hour.

use std::collections::{BTreeMap, BTreeSet};

use orbit_proto::dashboard::{
    Change, Compared, Count, KindResults, MAX_KINDS, Metric, OperationKinds, Query, Reason, Window,
};

use super::{Counted, Counter, Due, Found, HOUR, Probe, quantile, target_reasons};

/// What is asked about the times of a window. Every part of a histogram is scraped with the others and goes back with them, so its
/// count alone says how much was observed.
pub(super) const TIMES: [Probe; 7] = [
    Probe::Increase(Counter::KindDurations),
    Probe::Increase(Counter::KindSums),
    Probe::Observed(Counter::KindCounts),
    Probe::Resets(Counter::KindCounts),
    Probe::UnknownStart(Counter::KindCounts),
    Probe::Scrapes,
    Probe::LastHour,
];

/// The label that the Hub gives to every kind, command, caller or schedule after the first ones.
const OTHER: &str = "other";

/// The times of one window.
struct Times<'a> {
    /// What the histogram of each kind says.
    kinds: BTreeMap<&'a str, Histogram>,
    /// How often the counters were scraped, as [`Due`] counts it.
    scrapes: f64,
    /// Why the window is not whole for any kind.
    reasons: BTreeSet<Reason>,
}

#[derive(Default)]
struct Histogram {
    /// How many took at most each bound.
    buckets: Vec<(f64, f64)>,
    sum: f64,
    scrapes: f64,
    reset: bool,
    unknown_start: bool,
}

impl Histogram {
    /// How many there are: every one took at most the last bound.
    fn count(&self) -> f64 {
        let all = self.buckets.iter().find(|(bound, _)| bound.is_infinite());
        all.map_or(0.0, |(_, count)| *count)
    }
}

impl<'a> Times<'a> {
    fn new(scrapes: &Found, own: &'a Found, window: Window) -> Self {
        let hours = window.split(HOUR);
        let mut times = Self {
            kinds: BTreeMap::new(),
            scrapes: 0.0,
            reasons: hours
                .iter()
                .flat_map(|hour| target_reasons(scrapes, *hour))
                .collect(),
        };
        let end = window.end.timestamp_millis();
        let begun = own.get(&(Probe::LastHour, String::new(), end));
        let last = hours.last().map(|hour| target_reasons(scrapes, *hour));
        // Nothing has an increase before the second scrape. When none was missed, that one is not due yet.
        if begun.is_none_or(|scrapes| *scrapes < 2.0) && last.is_some_and(|all| all.is_empty()) {
            times.reasons.insert(Reason::Pending);
        }
        for ((probe, group, at), &value) in own {
            if *at != end || *probe == Probe::LastHour {
                continue;
            }
            let (kind, bound) = group.split_once('\n').unwrap_or((group, ""));
            if *probe == Probe::Scrapes {
                times.scrapes = value;
                continue;
            }
            let kind = times.kinds.entry(kind).or_default();
            match probe {
                Probe::Increase(Counter::KindDurations) => {
                    kind.buckets
                        .extend(bound.parse().ok().map(|bound: f64| (bound, value)));
                }
                Probe::Increase(_) => kind.sum = value,
                Probe::Observed(_) => kind.scrapes = value,
                Probe::Resets(_) => kind.reset = value > 0.0,
                Probe::UnknownStart(_) => kind.unknown_start = value > 0.0,
                Probe::Scrapes | Probe::Sources | Probe::Minutes | Probe::LastHour => {}
            }
        }
        let length = (window.end - window.start).num_milliseconds();
        times.scrapes = times.scrapes.min(Due::of(length).scrapes() as f64);
        times
    }

    /// Why the window is not whole for a histogram with so many `scrapes`, which went back or began above zero.
    fn missing(&self, scrapes: f64, reset: bool, unknown_start: bool) -> BTreeSet<Reason> {
        let absent = scrapes < self.scrapes && !self.reasons.contains(&Reason::Restored);
        let own = [
            (absent, Reason::Absent),
            (reset, Reason::Reset),
            (unknown_start, Reason::UnknownStart),
        ];
        let own = own
            .into_iter()
            .filter_map(|(found, reason)| found.then_some(reason));
        own.chain(self.reasons.iter().copied()).collect()
    }

    /// The time that `share` of those Operations of `kind` that were observed took at most.
    fn quantile(&self, kind: &str, share: f64) -> Count {
        let nothing = Histogram::default();
        let own = self.kinds.get(kind).unwrap_or(&nothing);
        let reasons = self.missing(own.scrapes, own.reset, own.unknown_start);
        known(quantile(share, own.buckets.clone()), reasons)
    }

    /// The mean of all kinds. One that is new takes only its first Operations from it, when it began with them, and nothing when
    /// it began at zero.
    fn mean(&self) -> Count {
        let all = || self.kinds.values();
        let scrapes = all().map(|one| one.scrapes).fold(0.0, f64::max);
        let reasons = self.missing(
            scrapes,
            all().any(|one| one.reset),
            all().any(|one| one.unknown_start),
        );
        let (sum, count) = all().fold((0.0, 0.0), |(sum, count), one| {
            (sum + one.sum, count + one.count())
        });
        known((count > 0.0).then(|| sum / count), reasons)
    }
}

/// A time and what it misses, or why there is none. One that waits only for the first scrape of an hour has no value until then.
fn known(value: Option<f64>, mut reasons: BTreeSet<Reason>) -> Count {
    let waits = reasons.iter().eq([&Reason::Pending]);
    let value = value.filter(|_| !waits);
    if value.is_none() && reasons.is_empty() {
        reasons.insert(Reason::NoEvents);
    }
    Count::new(value, reasons)
}

impl Counted {
    /// The kinds that ran where `query` reaches. Every selector has only those, so no other one is ranked or counted.
    pub(super) fn kinds(&self, query: &Query) -> OperationKinds {
        if !OperationKinds::reached(query) {
            return OperationKinds::gap(query, Reason::Unavailable);
        }
        let numbers = self.read(Counter::KindOperations);
        let times = query.reach.fleet.then(|| {
            let (scrapes, own) = self.read(Counter::KindDurations)?;
            let of = |window| Times::new(scrapes, own, window);
            Ok((of(query.current()), of(query.previous())))
        });
        let time = |of: &dyn Fn(&Times) -> Count| match &times {
            Some(Ok((current, previous))) => {
                let (current, previous) = (of(current), of(previous));
                let change = Change::between(&previous, &current);
                Compared {
                    change: change.filter(|_| !self.restored),
                    current,
                    previous,
                }
            }
            Some(Err(reason)) => OperationKinds::unread_times(query, *reason),
            None => OperationKinds::unread_times(query, Reason::FleetAccessRequired),
        };

        let mut names: BTreeSet<&str> = BTreeSet::new();
        if let Ok((_, own)) = numbers {
            names.extend(own.keys().map(|(_, group, _)| {
                group
                    .split_once('\n')
                    .map_or(group.as_str(), |(kind, _)| kind)
            }));
        }
        if let Some(Ok((current, previous))) = &times {
            names.extend(current.kinds.keys().chain(previous.kinds.keys()));
        }
        let found = names.into_iter().map(|kind| KindResults {
            kind: kind.to_owned(),
            finished: self.compared_by(query, |window| self.finished(kind, window)),
            failed: self.compared(Counter::KindOperations, &format!("{kind}\nfailed"), query),
            p50: time(&|times| times.quantile(kind, 0.5)),
            p95: time(&|times| times.quantile(kind, 0.95)),
        });
        let (found, more) = first(found.collect(), MAX_KINDS, |one| Rank {
            name: one.kind.clone(),
            finished: &one.finished,
            failed: &one.failed,
            slowest: Some(&one.p95),
        });
        let unread = [
            numbers.err(),
            times.as_ref().and_then(|all| all.as_ref().err().copied()),
        ];
        OperationKinds {
            found,
            more,
            mean: time(&|times| times.mean()),
            reasons: unread.into_iter().flatten().collect(),
        }
    }

    /// The Operations of `kind` that finished in each hour of `window`, with any status.
    fn finished(&self, kind: &str, window: Window) -> Vec<(Window, Count)> {
        let statuses = Metric::Operations.groups().iter();
        let statuses = statuses.map(|status| {
            let group = format!("{kind}\n{status}");
            self.hours(Counter::KindOperations, &group, window)
        });
        let statuses: Vec<_> = statuses.collect();
        let hours = window.split(HOUR).into_iter().enumerate();
        let hours = hours.map(|(at, hour)| {
            let counts = statuses.iter().map(|hours| hours[at].1.clone());
            (hour, Count::total(&counts.collect::<Vec<_>>()))
        });
        hours.collect()
    }
}

/// What decides the place of one in a list.
pub(super) struct Rank<'a> {
    pub(super) name: String,
    pub(super) finished: &'a Compared,
    pub(super) failed: &'a Compared,
    /// The time that says how slow it was, if it has any.
    pub(super) slowest: Option<&'a Compared>,
}

/// The first `most` of those in `all` of which anything finished, and whether there are more. Those with most failures in the
/// current window come first, then the slowest, then those that finished most often, and then the name decides. What the Hub counts
/// as `other` is no name of its own and comes last.
pub(super) fn first<T>(
    mut all: Vec<T>,
    most: usize,
    rank: impl Fn(&T) -> Rank<'_>,
) -> (Vec<T>, bool) {
    let known = |both: &Compared| {
        let values = [both.current.value, both.previous.value];
        values.into_iter().flatten().any(|value| value > 0.0)
    };
    all.retain(|one| {
        let rank = rank(one);
        known(rank.finished) || rank.slowest.is_some_and(known)
    });
    let value = |both: &Compared, unknown| both.current.value.unwrap_or(unknown);
    all.sort_by(|one, other| {
        let (one, other) = (rank(one), rank(other));
        let slowest = |rank: &Rank| rank.slowest.map_or(-1.0, |time| value(time, -1.0));
        // The estimates of the same number of failures differ in their fractions.
        let failures = |rank: &Rank| value(rank.failed, 0.0).round();
        let order = (one.name == OTHER).cmp(&(other.name == OTHER));
        order
            .then(failures(&other).total_cmp(&failures(&one)))
            .then(slowest(&other).total_cmp(&slowest(&one)))
            .then(value(other.finished, 0.0).total_cmp(&value(one.finished, 0.0)))
            .then_with(|| one.name.cmp(&other.name))
    });
    let more = all.len() > most;
    all.truncate(most);
    (all, more)
}
