//! What ran: the commands by name and caller, and the runs of schedules. [`Hub`] counts both as the Hub does.

use std::collections::BTreeMap;

use orbit_proto::dashboard::runs::{
    About, By, CommandResults, List, Lists, MAX_ERRORS, Only, Query, Reply, ScheduleResults,
};

use super::{super::runs::answer, *};

const START: &str = "2026-12-28T09:00:00Z";
const COMMANDS: &str = "orbit_commands_total";
const ERRORS: &str = "orbit_command_errors_total";
const TOOK: &str = "orbit_command_duration_seconds";
const RUNS: &str = "orbit_schedule_runs_total";
const LASTED: &str = "orbit_schedule_run_duration_seconds";
const COMMAND_BOUNDS: [&str; 13] = [
    "0.001", "0.005", "0.01", "0.025", "0.05", "0.1", "0.25", "0.5", "1.0", "5.0", "15.0", "60.0",
    "+Inf",
];
const SCHEDULE_BOUNDS: [&str; 13] = [
    "1.0", "5.0", "15.0", "30.0", "60.0", "300.0", "600.0", "1800.0", "3600.0", "7200.0",
    "14400.0", "21600.0", "+Inf",
];
const YESTERDAY: &str = "2026-12-28T13:05:00Z";
const TODAY: &str = "2026-12-29T13:05:00Z";

/// What the fixed queries about what ran find at `t`.
pub(super) fn evaluate(
    world: &World,
    expression: &str,
    t: i64,
) -> Option<Vec<(String, String, f64)>> {
    let number = |text: &str| text.parse::<i64>().unwrap();
    let last = |samples: &[(i64, f64)], t, range| Some(within(samples, t, range).last()?.1);
    let label = |series: &str, name: &str| {
        let value = series
            .split(['{', ',', '}'])
            .filter_map(|one| one.split_once('='));
        let mut value = value.filter(|(own, _)| *own == name);
        let value = value
            .next()
            .map(|(_, value)| value.trim_matches('"').to_owned());
        value.unwrap_or_default()
    };
    if let Some(p) = parts(expression, "sum by (LABEL) (last_over_time(SERIES[Nms]))") {
        let mut sums: BTreeMap<String, f64> = BTreeMap::new();
        for (series, samples) in world.select(&p[1]) {
            if let Some(value) = last(samples, t, number(&p[2])) {
                let group: Vec<_> = p[0].split(", ").map(|name| label(series, name)).collect();
                *sums.entry(group.join("\n")).or_default() += value;
            }
        }
        let sums = sums.into_iter();
        return Some(
            sums.map(|(group, sum)| (p[0].clone(), group, sum))
                .collect(),
        );
    }
    const GROWN: &str = "sum by (LABEL) (last_over_time(SERIES[Nms]) or label_replace(-last_over_time(SERIES[Nms] offset Nms) and on (epoch) last_over_time(SERIES[Nms]), \"at\", \"start\", \"\", \"\"))";
    // What each series grew by, by schedule and bound.
    let grown = |expression: &str| {
        let p = parts(expression, GROWN).unwrap_or_else(|| panic!("not grown: {expression}"));
        let (near, length) = (number(&p[2]), number(&p[5]));
        assert_eq!((&p[3], &p[4], &p[7]), (&p[1], &p[2], &p[2]));
        let there = world.select(&p[6]).into_iter();
        let there = there.filter(|(_, samples)| last(samples, t, near).is_some());
        let there: BTreeSet<_> = there.map(|(series, _)| label(series, "epoch")).collect();
        let mut all: BTreeMap<(String, String), f64> = BTreeMap::new();
        for (series, samples) in world.select(&p[1]) {
            let start = last(samples, t - length, near);
            let start = start.filter(|_| there.contains(&label(series, "epoch")));
            let Some(grown) = last(samples, t, near)
                .into_iter()
                .chain(start.map(|start| -start))
                .reduce(|a, b| a + b)
            else {
                continue;
            };
            let bound = p[0].split(", ").nth(1);
            let bound = bound.map_or(String::new(), |name| label(series, name));
            *all.entry((label(series, "schedule"), bound)).or_default() += grown;
        }
        all
    };
    let inner = expression.strip_prefix("min by (schedule) (histogram_quantile(1, ")?;
    let (buckets, rest) = inner.split_once(" or label_replace(sum")?;
    let (all, rest) = rest.split_once(", \"le\", \"1e+09\", \"\", \"\")) > 0 or label_replace(")?;
    let (sum, gate) = rest.split_once(", \"of\", \"sum\", \"\", \"\")) and on () ")?;
    let (sum, evidence) = sum.split_once(" and on (schedule) ")?;
    let all = format!("sum{all}");
    assert_eq!(evidence, format!("{all} > 0"));
    let (buckets, all, sum) = (grown(buckets), grown(&all), grown(sum));
    let p = parts(gate, "last_over_time(SERIES[Nms] offset Nms)").unwrap();
    let mut scraped = world.select(&p[0]).into_iter();
    if !scraped.any(|(_, one)| last(one, t - number(&p[2]), number(&p[1])).is_some()) {
        return Some(Vec::new());
    }
    let mut longest: BTreeMap<String, f64> = BTreeMap::new();
    for ((schedule, _), all) in all {
        if all > 0.0 {
            let own = buckets.iter();
            let own = own.filter(|((own, _), count)| *own == schedule && **count >= all);
            let bounds = own.map(|((_, bound), _)| bound.parse::<f64>().unwrap());
            let bound = bounds.fold(1e9, f64::min);
            longest.insert(schedule, bound);
        }
    }
    for ((schedule, _), seconds) in sum {
        // Only those with a run have a bound.
        if let Some(own) = longest.get_mut(&schedule) {
            *own = own.min(seconds);
        }
    }
    let found = longest.into_iter();
    let found = found.map(|(schedule, seconds)| ("schedule".to_owned(), schedule, seconds));
    Some(found.collect())
}

/// A command: when it was recorded, its name, its caller, its code when it failed, and its seconds.
type Called = (i64, String, String, Option<&'static str>, f64);
/// A run: when it ended, its schedule, its status and its seconds.
type Ran = (i64, String, &'static str, f64);

/// What the Hub counted.
#[derive(Default, Clone)]
struct Hub {
    commands: Vec<Called>,
    runs: Vec<Ran>,
    /// When it has the zero of every counter. Without one each begins with its first count.
    since: Option<i64>,
}

impl Hub {
    /// Every counter is there from the first scrape on.
    fn known() -> Self {
        Self {
            since: Some(0),
            ..Self::default()
        }
    }

    /// `count` calls of `command` by `caller` from `start` on, one in 1000 seconds.
    fn calls(
        mut self,
        start: &str,
        count: i64,
        command: &str,
        caller: &str,
        code: Option<&'static str>,
        seconds: f64,
    ) -> Self {
        let calls = (0..count).map(|i| {
            let time = at(start) + 1000 * i;
            (time, command.into(), caller.into(), code, seconds)
        });
        self.commands.extend(calls);
        self
    }

    fn ran(mut self, time: i64, schedule: &str, status: &'static str, seconds: f64) -> Self {
        self.runs.push((time, schedule.into(), status, seconds));
        self
    }

    /// Adds its counters to what `world` scrapes.
    fn scraped(&self, world: World) -> World {
        let mut world = world;
        // One counter for each set of labels, with what is added to it and when.
        let mut counters: BTreeMap<(String, String), Vec<(i64, f64)>> = BTreeMap::new();
        let mut add = |name: &str, labels: String, time: i64, value: f64| {
            let all = counters.entry((name.to_owned(), labels)).or_default();
            all.push((time, value));
        };
        let histogram = |add: &mut dyn FnMut(&str, String, i64, f64),
                         name: &str,
                         labels: &str,
                         bounds: &[&str],
                         (time, seconds): (i64, f64)| {
            for bound in bounds {
                let inside = seconds <= bound.parse().unwrap();
                let labels = format!("{labels},le=\"{bound}\"");
                add(
                    &format!("{name}_bucket"),
                    labels,
                    time,
                    f64::from(u8::from(inside)),
                );
            }
            add(&format!("{name}_count"), labels.to_owned(), time, 1.0);
            add(&format!("{name}_sum"), labels.to_owned(), time, seconds);
        };
        for (time, command, caller, code, seconds) in &self.commands {
            let status = code.map_or("succeeded", |_| "failed");
            for other in ["succeeded", "failed"] {
                let labels =
                    format!("command=\"{command}\",caller=\"{caller}\",status=\"{other}\"");
                add(
                    COMMANDS,
                    labels,
                    *time,
                    f64::from(u8::from(other == status)),
                );
            }
            if let Some(code) = code {
                let labels = format!("command=\"{command}\",code=\"{code}\"");
                add(ERRORS, labels, *time, 1.0);
            }
            let labels = format!("command=\"{command}\"");
            histogram(&mut add, TOOK, &labels, &COMMAND_BOUNDS, (*time, *seconds));
        }
        for (time, schedule, status, seconds) in &self.runs {
            for other in ["succeeded", "failed", "cancelled"] {
                if other != "cancelled" || other == *status {
                    let labels = format!("schedule=\"{schedule}\",status=\"{other}\"");
                    add(RUNS, labels, *time, f64::from(u8::from(other == *status)));
                }
            }
            let labels = format!("schedule=\"{schedule}\"");
            histogram(
                &mut add,
                LASTED,
                &labels,
                &SCHEDULE_BOUNDS,
                (*time, *seconds),
            );
        }
        for ((name, labels), mut added) in counters {
            added.sort_by_key(|one| one.0);
            let since = self.since.unwrap_or(added[0].0);
            let mut sum = 0.0;
            let sums = added.iter().map(|(time, value)| {
                sum += value;
                (*time, sum)
            });
            let sums: Vec<_> = sums.collect();
            world = world.with(&name, &format!("epoch=\"e2\",{labels}"), |t| {
                let past = sums.partition_point(|(time, _)| *time <= t);
                let value = past.checked_sub(1).map_or(0.0, |last| sums[last].1);
                (t >= since).then_some(value)
            });
        }
        world
    }

    fn world(&self) -> World {
        self.scraped(World::new(START, |_| false).one_epoch())
    }
}

fn ask(about: About, period: Period) -> Query {
    Query {
        about,
        end: NOW.parse().unwrap(),
        period,
    }
}

fn activity(only: Option<(By, &str)>) -> Query {
    let only = only.map(|(by, name)| Only {
        by,
        name: name.into(),
    });
    ask(About::Activity { only }, Period::Day)
}

fn schedules(fleet: bool, ids: &[Uuid]) -> Query {
    let ids = ids.to_vec();
    ask(About::Schedules { fleet, ids }, Period::Day)
}

/// An answer, which has to be one to its question.
async fn asked(source: &Source, query: &Query) -> Reply {
    let reply = answer(&source.url, query, PATIENCE).await;
    assert_eq!(reply.fault(query), None, "{reply:?}");
    reply
}

fn commands(reply: &Reply) -> &List<CommandResults> {
    match &reply.lists {
        Lists::Activity { commands, .. } => commands,
        Lists::Schedules { .. } => panic!("no commands"),
    }
}

fn runs(reply: &Reply) -> &List<ScheduleResults> {
    match &reply.lists {
        Lists::Schedules { schedules } => schedules,
        Lists::Activity { .. } => panic!("no schedules"),
    }
}

/// The callers, with how many finished and failed in the previous window and in the current one.
fn callers(reply: &Reply) -> Vec<(&str, [f64; 4])> {
    let Lists::Activity { callers, .. } = &reply.lists else {
        panic!("no callers")
    };
    let found = callers.found.iter();
    found
        .map(|one| (&*one.name, rounded(&one.finished, &one.failed)))
        .collect()
}

fn rounded(finished: &Compared, failed: &Compared) -> [f64; 4] {
    let all = [
        &finished.previous,
        &finished.current,
        &failed.previous,
        &failed.current,
    ];
    all.map(|count| count.value.map_or(-1.0, f64::round))
}

fn row(series: &Series) -> (Metric, &str, [Option<f64>; 2]) {
    let both = [&series.previous, &series.current];
    (series.metric, &series.group, both.map(|count| count.value))
}

/// Five commands by three nodes, the Hub and a stranger, in both windows.
fn five() -> Hub {
    let (denied, missing) = (Some("node_access.required"), Some("not_found"));
    let stranger = Some("peer.identity_unknown");
    Hub::known()
        .calls(YESTERDAY, 4, "node:update", "app-1", None, 0.02)
        .calls(TODAY, 9, "node:update", "app-1", None, 0.02)
        .calls(TODAY, 2, "node:update", "app-2", missing, 0.3)
        .calls(TODAY, 1, "node:update", "app-1", denied, 0.02)
        .calls(YESTERDAY, 3, "task:create", "app-3", None, 4.0)
        .calls(TODAY, 3, "task:create", "app-3", missing, 4.0)
        .calls(YESTERDAY, 5, "schedule:run", "orbit", None, 0.2)
        .calls(TODAY, 5, "schedule:run", "orbit", None, 0.2)
        .calls(YESTERDAY, 2, "node:list", "unknown", stranger, 0.002)
        .calls(TODAY, 3, "node:list", "unknown", stranger, 0.002)
        .calls(YESTERDAY, 1, "route:list", "app-2", denied, 0.02)
}

async fn activities(backend: Backend) {
    let source = backend.store(five().world()).await;
    let reply = asked(&source, &activity(None)).await;
    let named = reply.series.iter().map(row).collect::<Vec<_>>();
    for ((metric, group, values), (own, name, expected)) in named.into_iter().zip([
        (Metric::Commands, "total", [15.0, 23.0]),
        (Metric::Commands, "failed", [3.0, 9.0]),
        (Metric::CommandSeconds, "p50", [0.115, 0.02275]),
        (Metric::CommandSeconds, "p95", [4.0, 1.0 + 4.0 * 1.85 / 3.0]),
    ]) {
        assert_eq!((metric, group), (own, name));
        let fits = values.iter().zip(expected).all(|(v, e)| near(*v, e));
        assert!(fits, "{metric:?} {group}: {values:?}, not {expected:?}");
    }
    for series in &reply.series {
        assert_eq!(series.current.coverage, Coverage::Complete, "{series:?}");
        assert!(series.change.is_some(), "{series:?}");
    }
    // Each call is in the hour in which it took place, and an hour without any is zero.
    let eleven = "2026-12-29T11:00:00Z";
    let none = (Some(0.0), Coverage::Complete, vec![]);
    assert_eq!(bucket(&reply.series[0], eleven), none);
    let (value, ..) = bucket(&reply.series[1], "2026-12-29T13:00:00Z");
    assert!(near(value, 9.0), "{value:?}");
    let (time, coverage, why) = bucket(&reply.series[2], eleven);
    assert_eq!((time, coverage), (None, Coverage::Gap));
    assert_eq!(why, [Reason::NoEvents]);

    let list = commands(&reply);
    let found: Vec<_> = list.found.iter().map(|one| &*one.name).collect();
    // As often failed means that the slower one is first.
    let order = [
        "task:create",
        "node:update",
        "node:list",
        "schedule:run",
        "route:list",
    ];
    assert_eq!(
        (found, list.more, list.reasons.len()),
        (order.into(), false, 0)
    );
    let numbers = list
        .found
        .iter()
        .map(|one| rounded(&one.finished, &one.failed));
    let expected = [
        [3.0, 3.0, 0.0, 3.0],
        [4.0, 12.0, 0.0, 3.0],
        [2.0, 3.0, 2.0, 3.0],
        [5.0, 5.0, 0.0, 0.0],
        [1.0, 0.0, 1.0, 0.0],
    ];
    assert_eq!(numbers.collect::<Vec<_>>(), expected);
    let update = &list.found[1];
    assert!(near(update.p50.current.value, 0.019), "{update:?}");
    assert!(near(update.p95.current.value, 0.425), "{update:?}");
    assert!(update.p95.change.is_some());
    let codes = |one: &CommandResults| -> Vec<(String, f64)> {
        let errors = one.errors.as_ref().unwrap().iter();
        let errors = errors.map(|one| (one.code.clone(), one.count.value.unwrap().round()));
        errors.collect()
    };
    let expected = [
        ("not_found".to_owned(), 2.0),
        ("node_access.required".to_owned(), 1.0),
    ];
    assert_eq!(codes(update), expected);
    let most = update.most_failures.as_ref().unwrap();
    assert_eq!(
        (&*most.caller, most.count.value.unwrap().round()),
        ("app-2", 2.0)
    );
    // What failed in the period before only has no code now.
    assert_eq!(codes(&list.found[4]), []);
    assert_eq!(list.found[4].most_failures, None);
    assert_eq!(
        callers(&reply),
        [
            ("app-3", [3.0, 3.0, 0.0, 3.0]),
            ("unknown", [2.0, 3.0, 2.0, 3.0]),
            ("app-2", [1.0, 2.0, 1.0, 2.0]),
            ("app-1", [4.0, 10.0, 0.0, 1.0]),
            ("orbit", [5.0, 5.0, 0.0, 0.0]),
        ]
    );

    // One name narrows the series, and the lists stay. Nobody counted how long the commands of a caller took.
    for (only, expected) in [
        ((By::Command, "node:update"), vec![[4.0, 12.0], [0.0, 3.0]]),
        ((By::Caller, "app-2"), vec![[1.0, 2.0], [1.0, 2.0]]),
        ((By::Caller, "unknown"), vec![[2.0, 3.0], [2.0, 3.0]]),
    ] {
        let narrow = asked(&source, &activity(Some(only))).await;
        let counts = narrow.series.iter().take(2);
        let counts = counts.map(|one| row(one).2.map(|value| value.unwrap().round()));
        assert_eq!(counts.collect::<Vec<_>>(), expected, "{only:?}");
        let times = if only.0 == By::Command { 4 } else { 2 };
        assert_eq!(narrow.series.len(), times);
        if let Some(median) = narrow.series.get(2) {
            assert!(near(median.current.value, 0.019), "{median:?}");
        }
        assert_eq!(narrow.lists, reply.lists);
    }
    let nobody = asked(&source, &activity(Some((By::Command, "no:such")))).await;
    assert_eq!(nobody.series[0].current.value, None);
}

#[tokio::test]
async fn activity_has_the_commands_by_name_and_by_caller_in_both_windows() {
    activities(Backend::StandIn).await;
}

/// A scrape that was missed, a longer hole, and counters that began with their first count: what was measured is given, with what it
/// misses. Nothing is null but what nobody measured.
async fn incomplete(backend: Backend) {
    let missing = Some("not_found");
    let all = five().calls(
        "2026-12-29T20:30:00Z",
        1,
        "tool:update",
        "app-9",
        missing,
        0.02,
    );
    let missed = at("2026-12-29T14:20:17Z");
    let down = at("2026-12-29T17:10:00Z");
    let lost = BTreeSet::from([Reason::MissedScrapes]);
    for (name, hole) in [
        ("one scrape", missed..missed + 1),
        ("a hole", down..down + 900),
        ("over the turn of an hour", down - 1200..down + 300),
    ] {
        let world = World::new(START, |t| hole.contains(&t)).one_epoch();
        let source = backend.store(all.scraped(world)).await;
        let reply = asked(&source, &activity(None)).await;
        for series in &reply.series {
            assert_eq!(series.current.coverage, Coverage::Incomplete, "{name}");
            assert_eq!(series.current.reasons, lost, "{name}: {series:?}");
            assert!(series.current.value.is_some(), "{name}: {series:?}");
            assert_eq!(series.previous.coverage, Coverage::Complete, "{name}");
        }
        assert!(near(reply.series[0].current.value, 24.0), "{name}");
        // Only an hour that nobody saw begin or end has no number. What was done in it is in the window all the same.
        let seven = bucket(&reply.series[0], "2026-12-29T17:00:00Z");
        assert_eq!(seven.0.is_none(), name.starts_with("over"), "{name}");
        // An hour less is enough to compare how many there were, and not how long they took. Two are too much.
        let changes = reply.series.iter().map(|one| one.change.is_some());
        let counts = !name.starts_with("over");
        assert_eq!(changes.collect::<Vec<_>>(), [counts, counts, false, false]);
        let update = commands(&reply).found.iter();
        let update = update
            .clone()
            .find(|one| one.name == "node:update")
            .unwrap();
        for both in [&update.finished, &update.failed, &update.p50, &update.p95] {
            assert!(both.current.value.is_some(), "{name}: {both:?}");
            assert_eq!(both.current.reasons, lost, "{name}: {both:?}");
        }
        let code = &update.errors.as_ref().unwrap()[0];
        assert_eq!((&*code.code, &code.count.reasons), ("not_found", &lost));
    }

    // Now no counter has a zero before its first count, and the Hub made them all within the two days.
    let young = Hub {
        since: None,
        ..all.clone()
    };
    let source = backend.store(young.world()).await;
    let reply = asked(&source, &activity(None)).await;
    let total = &reply.series[0];
    assert!(near(total.current.value, 24.0), "{total:?}");
    assert_eq!(total.current.coverage, Coverage::Complete);
    assert!(near(reply.series[1].current.value, 10.0));
    let list = commands(&reply);
    let new = list
        .found
        .iter()
        .find(|one| one.name == "tool:update")
        .unwrap();
    assert_eq!(rounded(&new.finished, &new.failed), [-1.0, 1.0, -1.0, 1.0]);
    // Before its first count nothing says that there was none.
    assert_eq!(
        new.finished.current.reasons,
        BTreeSet::from([Reason::Absent])
    );
    assert_eq!(new.finished.change, None);
    assert!(near(new.p50.current.value, 0.0175), "{new:?}");
    let [code] = &**new.errors.as_ref().unwrap() else {
        panic!("{new:?}")
    };
    assert_eq!((&*code.code, code.count.value), ("not_found", Some(1.0)));

    // Before all of them are there, nobody knows what was done: that is no zero, and it compares with nothing.
    let late = Hub {
        since: Some(at("2026-12-29T12:30:00Z")),
        ..all
    };
    let source = backend.store(late.world()).await;
    let reply = asked(&source, &activity(None)).await;
    let total = &reply.series[0];
    let absent = vec![Reason::Absent];
    let eleven = bucket(total, "2026-12-29T11:00:00Z");
    assert_eq!(eleven, (None, Coverage::Gap, absent.clone()));
    assert_eq!(total.previous.value, None);
    assert_eq!(total.change, None);
    assert_eq!(total.current.coverage, Coverage::Incomplete);
}

#[tokio::test]
async fn activity_gives_what_was_measured_and_says_what_is_missing() {
    incomplete(Backend::StandIn).await;
}

/// Nothing goes on over a restore: the counts of both epochs are there, and nothing compares.
#[tokio::test]
async fn activity_compares_nothing_over_a_restore() {
    let restore = at("2026-12-29T18:30:00Z");
    let of = |epoch: &str, from: i64, to: i64| {
        let hub = Hub::known().calls(TODAY, 40, "node:update", "app-1", None, 0.02);
        let calls = hub
            .commands
            .into_iter()
            .filter(|one| (from..to).contains(&one.0));
        let hub = Hub {
            commands: calls.collect(),
            ..Hub::known()
        };
        let world = World::new(START, |_| false).with(EPOCH, "epoch=\"e2\"", |_| Some(1.0));
        let mut world = hub.scraped(world);
        for (series, samples) in &mut world.series {
            *series = series.replace(&LATER.simple().to_string(), epoch);
            samples.retain(|(t, _)| (from..to).contains(t));
        }
        world
    };
    let mut world = of(&EARLIER.simple().to_string(), 0, restore);
    let after = of(&LATER.simple().to_string(), restore, i64::MAX);
    world.series.extend(after.series);
    let source = Backend::StandIn.store(world).await;
    let reply = asked(&source, &activity(None)).await;
    let total = &reply.series[0];
    // Nobody saw what the old counters had between the last full hour and the restore.
    let value = total.current.value.unwrap();
    assert!((38.0..40.0).contains(&value), "{total:?}");
    assert_eq!(total.current.reasons, BTreeSet::from([Reason::Restored]));
    for one in &reply.series {
        assert_eq!(one.change, None);
    }
    let update = &commands(&reply).found[0];
    assert_eq!((update.finished.change, update.p95.change), (None, None));
}

/// The lists end after twenty and say that there are more. What the Hub calls `other` takes no place from a name.
#[tokio::test]
async fn twenty_of_21_commands_are_listed_and_all_are_counted() {
    let mut hub = Hub::known().calls(TODAY, 30, "other", "other", Some("other"), 4.0);
    for i in 1..=21 {
        let (name, node) = (format!("synthetic:{i:02}"), format!("node-{i:02}"));
        hub = hub.calls(TODAY, i, &name, &node, Some("not_found"), 0.02);
    }
    let codes = ["a.one", "a.two", "a.three", "a.four", "a.five", "a.six"];
    for (more, code) in (1..).zip(codes) {
        hub = hub.calls(
            TODAY,
            30 + more,
            "synthetic:21",
            "node-21",
            Some(code),
            0.02,
        );
    }
    let (url, queries) = stand_in(hub.world()).await;
    let source = Source { url, _server: None };
    let reply = asked(&source, &activity(None)).await;
    let list = commands(&reply);
    let found: Vec<_> = list.found.iter().map(|one| one.name.clone()).collect();
    let expected = (2..=21).rev().map(|i| format!("synthetic:{i:02}"));
    assert_eq!((found, list.more), (expected.collect(), true));
    let Lists::Activity { callers, .. } = &reply.lists else {
        unreachable!()
    };
    assert_eq!((callers.found.len(), callers.more), (20, true));
    let all = 30 + (1..=21).sum::<i64>() + (31..=36).sum::<i64>();
    assert!(near(reply.series[0].current.value, all as f64));
    // The codes of a command are cut too, those that came most often first.
    let errors = list.found[0].errors.as_ref().unwrap();
    let first: Vec<_> = errors.iter().map(|one| &*one.code).collect();
    assert_eq!(first, ["a.six", "a.five", "a.four", "a.three", "a.two"]);
    assert_eq!(first.len(), MAX_ERRORS);
    // However many names there are, the node asks as often.
    let many = std::mem::take(&mut *queries.lock().unwrap()).len();
    let (url, queries) = stand_in(five().world()).await;
    asked(&Source { url, _server: None }, &activity(None)).await;
    assert_eq!(queries.lock().unwrap().len(), many);
}

const MINUTELY: Uuid = Uuid::from_u128(1);
const DAILY: Uuid = Uuid::from_u128(2);
const LONG: Uuid = Uuid::from_u128(3);
const GONE: Uuid = Uuid::from_u128(4);
const NEVER: Uuid = Uuid::from_u128(5);

/// A schedule that runs every minute and failed once, one that runs once a day, one that took nine hours, and one that is deleted.
fn four() -> Hub {
    let mut hub = Hub::known();
    let minutes = (at(START) + 5..at(NOW)).step_by(60);
    for (i, t) in minutes.enumerate() {
        let status = if i == 1800 { "failed" } else { "succeeded" };
        // Every seventh takes ten times as long.
        let seconds = if i % 7 == 0 { 8.0 } else { 0.8 };
        hub = hub.ran(t, &MINUTELY.to_string(), status, seconds);
    }
    let (night, later) = (at("2026-12-29T03:11:07Z"), at("2026-12-30T03:12:09Z"));
    hub.ran(night, &DAILY.to_string(), "succeeded", 640.25)
        .ran(later, &DAILY.to_string(), "succeeded", 702.5)
        .ran(
            at("2026-12-30T07:30:00Z"),
            &LONG.to_string(),
            "cancelled",
            32_400.0,
        )
        .ran(
            at("2026-12-29T19:00:30Z"),
            &GONE.to_string(),
            "failed",
            50.0,
        )
}

async fn ended(backend: Backend) {
    let source = backend.store(four().world()).await;
    let ids = [MINUTELY, DAILY, LONG, NEVER];
    let reply = asked(&source, &schedules(true, &ids)).await;
    let [total, failed, longest] = &*reply.series else {
        panic!("{:?}", reply.series)
    };
    // The whole fleet has what the deleted one ran too.
    assert!(near(total.current.value, 1422.0 + 3.0), "{total:?}");
    assert_eq!(failed.current.value.unwrap().round(), 2.0);
    assert_eq!(longest.metric, Metric::ScheduleRunSeconds);
    assert_eq!(longest.current.value, Some(32_400.0));
    assert_eq!(longest.previous.value, Some(640.25));
    assert_eq!(longest.change.unwrap().difference, 32_400.0 - 640.25);
    for series in &reply.series {
        assert_eq!(series.current.coverage, Coverage::Complete, "{series:?}");
    }
    // A run that is alone in its hour is known exactly, and one of many as the bound of its bucket.
    for (hour, seconds) in [
        ("2026-12-29T19:00:00Z", 50.0),
        ("2026-12-30T03:00:00Z", 702.5),
        ("2026-12-30T07:00:00Z", 32_400.0),
        ("2026-12-30T08:00:00Z", 15.0),
    ] {
        let found = bucket(longest, hour);
        assert_eq!(found, (Some(seconds), Coverage::Complete, vec![]), "{hour}");
    }

    let list = runs(&reply);
    let found: Vec<_> = list.found.iter().map(|one| one.id).collect();
    assert_eq!((found, list.more), (vec![MINUTELY, LONG, DAILY], false));
    let [often, long, daily] = &*list.found else {
        unreachable!()
    };
    assert!(near(often.finished.current.value, 1422.0), "{often:?}");
    assert_eq!(often.failed.current.value.unwrap().round(), 1.0);
    assert_eq!(often.longest.current.value, Some(15.0));
    assert_eq!(rounded(&long.finished, &long.failed), [0.0, 1.0, 0.0, 0.0]);
    assert_eq!(long.longest.current.value, Some(32_400.0));
    let nothing = Count::new(None, BTreeSet::from([Reason::NoEvents]));
    assert_eq!(long.longest.previous, nothing);
    assert_eq!(
        rounded(&daily.finished, &daily.failed),
        [1.0, 1.0, 0.0, 0.0]
    );
    assert_eq!(daily.longest.current.value, Some(702.5));
    assert!((daily.longest.change.unwrap().difference - 62.25).abs() < 1e-6);

    // A limited reader gets what it is without the others, in the sums as in the list.
    let query = schedules(false, &[DAILY, NEVER]);
    let limited = asked(&source, &query).await;
    let mut alone = four();
    alone.runs.retain(|one| one.1 == DAILY.to_string());
    let alone = backend.store(alone.world()).await;
    assert_eq!(limited, asked(&alone, &query).await);
    assert_eq!(limited.series[0].current.value.unwrap().round(), 1.0);
    assert_eq!(runs(&limited).found.len(), 1);
}

#[tokio::test]
async fn schedules_have_their_runs_failures_and_longest_run() {
    ended(Backend::StandIn).await;

    // Whoever reaches no schedule gets nothing, and nobody is asked.
    let (url, queries) = stand_in(four().world()).await;
    let source = Source { url, _server: None };
    let reply = asked(&source, &schedules(false, &[])).await;
    assert_eq!((reply.series.len(), reply.counts().count()), (0, 0));
    assert!(queries.lock().unwrap().is_empty());
    asked(&source, &schedules(false, &[DAILY])).await;
    let own = format!("schedule=\"{DAILY}\"");
    for query in queries.lock().unwrap().iter() {
        // The last one of the longest run has its bound before that.
        let counters = query.matches("orbit_schedule_").count();
        assert_eq!(query.matches(&own).count(), counters, "{query}");
    }
}

/// The longest run with a missed scrape is given and marked, and so is the first run of a new schedule.
async fn young_schedules(backend: Backend) {
    let missed = at("2026-12-29T14:20:17Z");
    let world = World::new(START, |t| t == missed).one_epoch();
    let source = backend.store(four().scraped(world)).await;
    let reply = asked(&source, &schedules(true, &[DAILY])).await;
    for one in [
        &reply.series[2].current,
        &runs(&reply).found[0].longest.current,
    ] {
        assert!(one.value.is_some(), "{one:?}");
        assert_eq!(one.reasons, BTreeSet::from([Reason::MissedScrapes]));
    }
    let hour = bucket(&reply.series[2], "2026-12-29T14:00:00Z");
    let lost = vec![Reason::MissedScrapes];
    assert_eq!(hour, (Some(15.0), Coverage::Incomplete, lost));

    let first = Hub {
        since: None,
        ..four()
    };
    let source = backend.store(first.world()).await;
    let reply = asked(&source, &schedules(true, &[DAILY, LONG])).await;
    let [long, daily] = &*runs(&reply).found else {
        panic!("{reply:?}")
    };
    assert_eq!(
        rounded(&long.finished, &long.failed),
        [-1.0, 1.0, -1.0, 0.0]
    );
    assert_eq!(long.longest.current.value, Some(32_400.0));
    let absent = BTreeSet::from([Reason::Absent]);
    assert_eq!(long.longest.current.reasons, absent);
    assert_eq!(daily.longest.previous.value, Some(640.25));
    assert_eq!(daily.longest.current.coverage, Coverage::Complete);

    // After a hole nobody knows when a histogram that is new there began, so its runs are not those of that hour.
    let down = at("2026-12-30T06:20:00Z")..at("2026-12-30T08:20:00Z");
    let world = World::new(START, |t| down.contains(&t)).one_epoch();
    let source = backend.store(first.scraped(world)).await;
    let reply = asked(&source, &schedules(true, &[LONG])).await;
    let long = runs(&reply).found.first();
    assert!(long.is_none_or(|one| one.longest.current.value.is_none()));
}

#[tokio::test]
async fn schedules_give_the_longest_run_that_was_measured() {
    young_schedules(Backend::StandIn).await;
}

/// Each scenario finds the same in the Prometheus in `ORBIT_TEST_PROMETHEUS`.
#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn what_ran_is_the_same_from_a_real_prometheus() {
    let real = Backend::Prometheus;
    futures::join!(
        activities(real),
        incomplete(real),
        ended(real),
        young_schedules(real),
        same_second(real),
        first_scrapes(real)
    );
}

/// One query that fails takes only its own numbers with it. What is left says so.
#[tokio::test]
async fn one_counter_that_cannot_be_read_takes_only_its_own_numbers() {
    let broken = async |world: World, fails: &'static str| {
        let (inner, _) = stand_in(world).await;
        let client = hardened_client(PATIENCE, PATIENCE).build().unwrap();
        let partly = get(async move |uri: axum::http::Uri, Params(p): Parameters| {
            if p.get("query").is_some_and(|query| query.contains(fails)) {
                return (StatusCode::INTERNAL_SERVER_ERROR, Vec::new());
            }
            let answer = client.get(format!("{inner}{uri}")).send().await.unwrap();
            (StatusCode::OK, answer.bytes().await.unwrap().to_vec())
        });
        Source {
            url: serve(Router::new().fallback(partly)).await,
            _server: None,
        }
    };
    let unread = BTreeSet::from([Reason::Unavailable]);
    // What fails, which series are left, and whether the commands have their numbers, times, codes and callers.
    for (fails, series, parts, callers) in [
        ("by (epoch, status)", [false, true], [true; 4], 5),
        ("by (epoch, le)", [true, false], [true; 4], 5),
        (
            "by (epoch, command, status)",
            [true; 2],
            [false, true, true, true],
            5,
        ),
        (
            "by (epoch, command, le)",
            [true; 2],
            [true, false, true, true],
            5,
        ),
        (
            "by (epoch, command, code)",
            [true; 2],
            [true, true, false, true],
            5,
        ),
        (
            "by (epoch, command, caller)",
            [true; 2],
            [true, true, true, false],
            5,
        ),
        ("by (epoch, caller, status)", [true; 2], [true; 4], 0),
    ] {
        let source = broken(five().world(), fails).await;
        let reply = asked(&source, &activity(None)).await;
        let known = [0, 2].map(|at| reply.series[at].current.value.is_some());
        assert_eq!(known, series, "{fails}");
        let list = commands(&reply);
        let one = list.found.iter().find(|one| one.name == "node:update");
        let one = one.unwrap();
        let found = [
            one.finished.current.value.is_some(),
            one.p95.current.value.is_some(),
            one.errors.is_some(),
            one.most_failures.is_some(),
        ];
        assert_eq!(found, parts, "{fails}");
        assert_eq!(list.reasons == unread, parts.contains(&false), "{fails}");
        assert_eq!(self::callers(&reply).len(), callers, "{fails}");
        assert_eq!(reply.lists.reasons() == unread, series == [true; 2]);
    }
    for (fails, known) in [
        ("by (epoch, status)", [false, true, true, true]),
        ("by (epoch, schedule, status)", [true, true, false, true]),
        ("histogram_quantile", [true, false, true, false]),
    ] {
        let source = broken(four().world(), fails).await;
        let reply = asked(&source, &schedules(true, &[DAILY])).await;
        let one = &runs(&reply).found[0];
        let found = [
            &reply.series[0].current,
            &reply.series[2].current,
            &one.finished.current,
            &one.longest.current,
        ];
        assert_eq!(found.map(|count| count.value.is_some()), known, "{fails}");
    }
}

/// However Prometheus fails, and whatever is asked, the answer has every bucket and says why nothing is in it.
#[tokio::test]
async fn a_failing_prometheus_leaves_what_ran_as_gaps() {
    let gone = Source {
        url: "http://127.0.0.1:1".into(),
        _server: None,
    };
    let unread = BTreeSet::from([Reason::Unavailable]);
    for query in [activity(None), schedules(true, &[DAILY])] {
        let query = Query {
            period: Period::Week,
            ..query
        };
        let reply = asked(&gone, &query).await;
        assert_eq!(reply.series[0].buckets.len(), 56);
        assert!(reply.counts().all(|one| one.reasons == unread));
        assert_eq!(reply.lists.reasons(), unread);
    }
    // No name can get a query of its own in.
    let (url, queries) = stand_in(five().world()).await;
    let query = activity(Some((By::Caller, "x\"} or up{y=\"")));
    let reply = answer(&url, &query, PATIENCE).await;
    assert!(reply.counts().all(|one| one.value.is_none()));
    assert!(queries.lock().unwrap().is_empty());
}

/// Until a scrape within a new hour nothing is known about it, also when one just before it is near or the first one was missed. What
/// was done before is in the window all the same. After a scrape, nothing done is zero.
async fn first_scrapes(backend: Backend) {
    let (before, first) = (at("2026-12-30T09:59:17Z"), at("2026-12-30T10:00:17Z"));
    let (waits, lost) = ([Reason::Pending], [Reason::MissedScrapes]);
    for (name, missed, seconds, known, why) in [
        ("not due yet", 0, 5, false, &waits[..]),
        ("scraped", 0, 30, true, &[]),
        ("the first one was missed", first, 45, false, &lost),
        ("the second one came", first, 90, true, &lost),
        ("the one before was missed", before, 45, true, &lost),
    ] {
        let hub = four();
        let world = World::new(START, |t| t == missed).one_epoch();
        let world = hub.scraped(five().scraped(world));
        let source = backend.store(world).await;
        let end = DateTime::from_timestamp(at("2026-12-30T10:00:00Z") + seconds, 0).unwrap();
        let why: BTreeSet<Reason> = why.iter().copied().collect();
        let reply = asked(
            &source,
            &Query {
                end,
                ..activity(None)
            },
        )
        .await;
        for series in &reply.series[..2] {
            let last = &series.buckets.last().unwrap().count;
            assert_eq!(last.value, known.then_some(0.0), "{name}: {last:?}");
            assert_eq!(last.reasons, why, "{name}");
        }
        let total = &reply.series[0];
        assert_eq!(total.current.value, Some(23.0), "{name}");
        assert_eq!(total.current.reasons, why, "{name}");
        let query = schedules(true, &[MINUTELY]);
        let reply = asked(&source, &Query { end, ..query }).await;
        for series in [&reply.series[0], &reply.series[2]] {
            let last = &series.buckets.last().unwrap().count;
            assert_eq!(last.value.is_some(), known, "{name}: {last:?}");
            assert!(series.current.value.is_some(), "{name}");
        }
    }
}

#[tokio::test]
async fn what_ran_waits_for_a_scrape_within_the_hour() {
    first_scrapes(Backend::StandIn).await;
}

/// A run that began and ended in the same second took no time, which is measured. An hour without a run has no longest one.
async fn same_second(backend: Backend) {
    let quick = Hub::known()
        .ran(
            at("2026-12-29T03:11:07Z"),
            &DAILY.to_string(),
            "succeeded",
            2.0,
        )
        .ran(
            at("2026-12-30T03:12:09Z"),
            &DAILY.to_string(),
            "succeeded",
            0.0,
        );
    let source = backend.store(quick.world()).await;
    let reply = asked(&source, &schedules(true, &[DAILY])).await;
    let longest = &reply.series[2];
    let none = (None, Coverage::Gap, vec![Reason::NoEvents]);
    let zero = (Some(0.0), Coverage::Complete, vec![]);
    assert_eq!(bucket(longest, "2026-12-30T03:00:00Z"), zero);
    assert_eq!(bucket(longest, "2026-12-30T04:00:00Z"), none);
    assert_eq!(longest.current.value, Some(0.0));
    let row = &runs(&reply).found[0].longest;
    let both = [&row.previous, &row.current].map(|count| count.value);
    assert_eq!(both, [Some(2.0), Some(0.0)]);
    assert_eq!(row.change.unwrap().difference, -2.0);
}

#[tokio::test]
async fn a_run_within_one_second_took_no_time() {
    same_second(Backend::StandIn).await;
}
