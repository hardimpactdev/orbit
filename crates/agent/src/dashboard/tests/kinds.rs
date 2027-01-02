//! Which kinds of Operations an answer names, and what it says of each.

use orbit_proto::dashboard::{KindResults, OperationKinds};

use super::*;

const HISTOGRAM: &str = "orbit_operation_duration_seconds";
const START: &str = "2026-12-28T09:00:00Z";
/// The upper bounds of the Hub's histogram, as Prometheus writes them.
const BOUNDS: [&str; 13] = [
    "1.0", "5.0", "15.0", "30.0", "60.0", "120.0", "300.0", "600.0", "1200.0", "1800.0", "3600.0",
    "7200.0", "+Inf",
];
const OWN: Uuid = Uuid::from_u128(9);
const OTHERS: Uuid = Uuid::from_u128(10);

/// An Operation: when it finished, how many seconds it took, its status and its node.
type Ran = (i64, f64, &'static str, Uuid);

/// The question about the last day of the whole `fleet`, or of the machine [`OWN`] alone.
fn about(fleet: bool) -> Query {
    let one = query(NODE, Period::Day);
    Query {
        scope: Scope::Granted,
        reach: Reach {
            fleet,
            ..one.reach.clone()
        },
        ..one
    }
}

/// How many of the sorted `times` there are up to `t`.
fn until(times: &[i64], t: i64) -> f64 {
    times.partition_point(|time| *time <= t) as f64
}

/// The numbers of the Operations of `kind` by node and status, from `since` on.
fn numbers(mut world: World, kind: &str, since: i64, ran: &[Ran]) -> World {
    let nodes: BTreeSet<_> = ran.iter().map(|one| one.3).collect();
    for node in nodes {
        for status in ["succeeded", "failed", "cancelled"] {
            let own = ran.iter().filter(|one| (one.2, one.3) == (status, node));
            let mut own: Vec<_> = own.map(|one| one.0).collect();
            own.sort_unstable();
            let labels =
                format!("epoch=\"e2\",kind=\"{kind}\",node=\"{node}\",status=\"{status}\"");
            world = world.with(OPERATIONS, &labels, |t| {
                (t >= since).then(|| until(&own, t))
            });
        }
    }
    world
}

/// The histogram of the times of `kind`, from `since` on.
fn times(mut world: World, kind: &str, since: i64, ran: &[Ran]) -> World {
    for bound in BOUNDS {
        let most: f64 = bound.parse().unwrap();
        let own = ran.iter().filter(|one| one.1 <= most);
        let mut own: Vec<_> = own.map(|one| one.0).collect();
        own.sort_unstable();
        let labels = format!("epoch=\"e2\",kind=\"{kind}\",le=\"{bound}\"");
        let count = |t: i64| (t >= since).then(|| until(&own, t));
        world = world.with(&format!("{HISTOGRAM}_bucket"), &labels, count);
        if bound == "+Inf" {
            let labels = format!("epoch=\"e2\",kind=\"{kind}\"");
            world = world.with(&format!("{HISTOGRAM}_count"), &labels, count);
            world = world.with(&format!("{HISTOGRAM}_sum"), &labels, |t| {
                let past = ran.iter().filter(|one| one.0 <= t);
                (t >= since).then(|| past.map(|one| one.1).sum())
            });
        }
    }
    world
}

/// Everything that the Hub counts of `kind`, which was there from the first scrape on.
fn kind(world: World, kind: &str, ran: &[Ran]) -> World {
    times(numbers(world, kind, 0, ran), kind, 0, ran)
}

/// As many Operations of `seconds` as `finished` says for each window, on `node`. The first ones of them failed.
fn both(finished: [usize; 2], failed: [usize; 2], seconds: f64, node: Uuid) -> Vec<Ran> {
    let starts = [at("2026-12-28T13:05:00Z"), at("2026-12-29T13:05:00Z")];
    let mut ran = Vec::new();
    for (window, start) in starts.into_iter().enumerate() {
        for i in 0..finished[window] {
            let status = if i < failed[window] {
                "failed"
            } else {
                "succeeded"
            };
            ran.push((
                start + 1000 * i64::try_from(i).unwrap(),
                seconds,
                status,
                node,
            ));
        }
    }
    ran
}

/// Four kinds that ran in both windows and one that never did. What the Hub calls `other` failed most, and two failed as often in
/// the current window. The faster one of these ran on the machine that a limited caller reaches, with one of the others.
fn four() -> World {
    four_in(World::new(START, |_| false))
}

/// As [`four`], with the scrapes of `world`.
fn four_in(world: World) -> World {
    let world = world.one_epoch();
    let world = kind(world, "idle.kind", &both([0, 0], [0, 0], 1.0, OWN));
    let world = kind(world, "other", &both([30, 30], [9, 9], 3.0, OTHERS));
    let world = kind(
        world,
        "instance.create",
        &both([3, 6], [0, 4], 400.0, OTHERS),
    );
    let mut start = both([8, 20], [2, 0], 0.5, OTHERS);
    start.extend(both([1, 2], [0, 1], 0.5, OWN).into_iter().map(|mut one| {
        one.0 += 7;
        one
    }));
    let world = kind(world, "process.start", &start);
    // One of these was cancelled, which is a finish too.
    let mut update = both([5, 10], [1, 4], 3.0, OWN);
    update.last_mut().unwrap().2 = "cancelled";
    kind(world, "tool.update", &update)
}

fn list(reply: &Reply) -> &OperationKinds {
    reply.operation_kinds.as_ref().unwrap()
}

fn names(kinds: &OperationKinds) -> Vec<&str> {
    kinds.found.iter().map(|one| &*one.kind).collect()
}

fn named<'a>(kinds: &'a OperationKinds, name: &str) -> &'a KindResults {
    kinds.found.iter().find(|one| one.kind == name).unwrap()
}

/// `both` has `before` and `now`, all of it observed, and the change between them.
fn assert_known(name: &str, both: &Compared, [before, now]: [f64; 2]) {
    for (count, expected) in [(&both.previous, before), (&both.current, now)] {
        assert_eq!(count.coverage, Coverage::Complete, "{name}: {both:?}");
        let error = (count.value.unwrap() - expected).abs();
        assert!(error <= 0.03 * expected, "{name}, not {expected}: {both:?}");
    }
    let change = both.change.unwrap();
    let error = (change.difference - (now - before)).abs();
    assert!(error <= 0.03 * (now + before), "{name}: {both:?}");
    assert_eq!(change.ratio.is_none(), before == 0.0, "{name}: {both:?}");
}

async fn listed(backend: Backend) {
    let query = about(true);
    let reply = backend.store(four()).await.ask(&query).await;
    assert_eq!(reply.fault(&query), None);
    let kinds = list(&reply);
    // Those with most failures first, of two with as many the slower one, and what is no kind of its own at the end.
    let expected = ["instance.create", "tool.update", "process.start", "other"];
    assert_eq!(names(kinds), expected);
    assert_eq!((kinds.more, &kinds.reasons), (false, &BTreeSet::new()));
    for (name, finished, failed, p50, p95) in [
        ("instance.create", [3.0, 6.0], [0.0, 4.0], 450.0, 585.0),
        ("tool.update", [5.0, 10.0], [1.0, 4.0], 3.0, 4.8),
        ("process.start", [9.0, 22.0], [2.0, 1.0], 0.5, 0.95),
        ("other", [30.0, 30.0], [9.0, 9.0], 3.0, 4.8),
    ] {
        let one = named(kinds, name);
        assert_known(name, &one.finished, finished);
        assert_known(name, &one.failed, failed);
        assert_known(name, &one.p50, [p50, p50]);
        assert_known(name, &one.p95, [p95, p95]);
    }
    // All seconds by all Operations, also those of a kind that is not in the list.
    let before = (3.0 * 400.0 + 5.0 * 3.0 + 9.0 * 0.5 + 30.0 * 3.0) / 47.0;
    let now = (6.0 * 400.0 + 10.0 * 3.0 + 22.0 * 0.5 + 30.0 * 3.0) / 68.0;
    assert_known("the mean", &kinds.mean, [before, now]);
}

/// A caller with access to one machine gets the kinds that ran there, with what they did there. The answer is what it is without
/// the others, so it has no trace of them.
async fn limited(backend: Backend) {
    let query = about(false);
    let reply = backend.store(four()).await.ask(&query).await;
    assert_eq!(reply.fault(&query), None);
    let kinds = list(&reply);
    assert_eq!(names(kinds), ["tool.update", "process.start"]);
    assert_eq!((kinds.more, &kinds.reasons), (false, &BTreeSet::new()));
    assert_known("own", &named(kinds, "tool.update").finished, [5.0, 10.0]);
    assert_known("own", &named(kinds, "process.start").finished, [1.0, 2.0]);
    assert_known("own", &named(kinds, "process.start").failed, [0.0, 1.0]);
    let refused = Compared::gap(Reason::FleetAccessRequired);
    assert_eq!(kinds.mean, refused);
    for one in &kinds.found {
        assert_eq!((&one.p50, &one.p95), (&refused, &refused));
    }

    let mut alone = four();
    let node = format!("node=\"{OTHERS}\"");
    alone
        .series
        .retain(|(series, _)| !series.contains(&node) && !series.contains(HISTOGRAM));
    assert_eq!(reply, backend.store(alone).await.ask(&query).await);
}

/// Adds `name` with all of `ran`, which the Hub counted in another epoch until `restore`.
fn restored(world: World, name: &str, restore: i64, ran: &[Ran]) -> World {
    let world = world
        .with(EPOCH, "epoch=\"e1\"", |t| (t < restore).then_some(1.0))
        .with(EPOCH, "epoch=\"e2\"", |t| (t >= restore).then_some(2.0));
    let after: Vec<Ran> = ran.iter().filter(|one| one.0 > restore).copied().collect();
    let mut before = kind(world.clone(), name, ran);
    for (series, samples) in &mut before.series {
        *series = series.replace(&LATER.simple().to_string(), &EARLIER.simple().to_string());
        samples.retain(|(t, _)| *t < restore);
    }
    let known = world.series.len();
    let mut world = times(numbers(world, name, restore, &after), name, restore, &after);
    world.series.extend(before.series.split_off(known));
    world
}

/// A kind says of a window what the totals say, by the same rules. With only one kind its times are the totals themselves: those
/// of what was measured, with what is missing.
async fn alike(backend: Backend) {
    let (missed, down) = (at("2026-12-29T14:20:17Z"), at("2026-12-29T16:10:00Z"));
    // An Operation every ten minutes, of which every third failed. Those around the longest hole took longer than any other.
    let ran = (0..310_i64).map(|i| {
        let t = at(START) + 300 + i * 600;
        let status = if i % 3 == 0 { "failed" } else { "succeeded" };
        let seconds = if (down..down + 900).contains(&t) {
            5000.0
        } else {
            [0.5, 3.0, 40.0, 400.0][usize::try_from(i % 4).unwrap()]
        };
        (t, seconds, status, OWN)
    });
    let ran: Vec<Ran> = ran.collect();
    let created = at("2026-12-29T20:30:00Z");
    let later: Vec<Ran> = ran.iter().filter(|one| one.0 > created).copied().collect();
    let whole = World::new(START, |_| false).one_epoch();
    let holes = World::new(START, |t| t == missed || (down..down + 900).contains(&t)).one_epoch();
    let single = World::new(START, |t| t == missed).one_epoch();
    // The Hub is away for two minutes every four hours, in the middle of an hour.
    let restarts = World::new(START, |t| (t - at(START) - 1800).rem_euclid(14_400) < 120);
    let young = World::new("2026-12-29T09:00:00Z", |_| false).one_epoch();
    let noon = World::new("2026-12-29T12:00:00Z", |_| false).one_epoch();
    // They began 30 hours before the end, when there had been Operations already.
    let known = World::new("2026-12-29T04:42:00Z", |_| false).one_epoch();
    let mut back = kind(whole.clone(), "node.converge", &ran);
    for (series, samples) in &mut back.series {
        let from = samples.partition_point(|(t, _)| *t < created);
        if !series.starts_with(EPOCH) {
            let stood = samples[from].1;
            for (_, value) in &mut samples[from..] {
                *value -= stood / 2.0;
            }
        }
    }
    let lost = BTreeSet::from([Reason::MissedScrapes]);
    let unseen = BTreeSet::from([Reason::MissedScrapes, Reason::UnknownStart]);
    let none = BTreeSet::new();
    for (name, world, now, before) in [
        (
            "whole",
            kind(whole.clone(), "node.converge", &ran),
            none.clone(),
            none.clone(),
        ),
        (
            "holes",
            kind(holes, "node.converge", &ran),
            lost.clone(),
            none.clone(),
        ),
        (
            "one scrape less",
            kind(single, "node.converge", &ran),
            lost.clone(),
            none.clone(),
        ),
        (
            "restarts",
            kind(restarts.one_epoch(), "node.converge", &ran),
            lost.clone(),
            lost.clone(),
        ),
        // The counters are a day old, so there is little of the period before.
        (
            "young",
            kind(young, "node.converge", &ran),
            none.clone(),
            unseen.clone(),
        ),
        // And here there is nothing of it.
        (
            "since noon",
            kind(noon, "node.converge", &ran),
            unseen.clone(),
            lost.clone(),
        ),
        (
            "30 hours old",
            kind(known, "node.converge", &ran),
            none.clone(),
            unseen.clone(),
        ),
        (
            "a new kind",
            times(
                numbers(whole.clone(), "node.converge", created, &later),
                "node.converge",
                created,
                &later,
            ),
            BTreeSet::from([Reason::Absent]),
            BTreeSet::from([Reason::Absent]),
        ),
        (
            "a counter that went back",
            back,
            BTreeSet::from([Reason::Reset]),
            none.clone(),
        ),
        (
            "a restored database",
            restored(World::new(START, |_| false), "node.converge", created, &ran),
            BTreeSet::from([Reason::Restored]),
            none.clone(),
        ),
    ] {
        let source = backend.store(world).await;
        for end in [NOW, "2026-12-30T10:00:00Z"] {
            let query = Query {
                end: end.parse().unwrap(),
                ..about(true)
            };
            let reply = source.ask(&query).await;
            assert_eq!(reply.fault(&query), None, "{name}");
            let kinds = list(&reply);
            let [one] = &*kinds.found else {
                panic!("{name}: {kinds:?}")
            };
            let of = |metric, group: &str| {
                let mut all = reply.series.iter();
                all.find(|one| one.metric == metric && one.group == group)
                    .unwrap()
            };
            let total = of(Metric::Operations, "failed");
            let total = Compared {
                current: total.current.clone(),
                previous: total.previous.clone(),
                change: total.change,
            };
            assert_eq!(one.failed, total, "{name} {end}");
            let all =
                ["succeeded", "failed", "cancelled"].map(|status| of(Metric::Operations, status));
            for (found, own) in [
                (&one.finished.current, all.map(|one| &one.current)),
                (&one.finished.previous, all.map(|one| &one.previous)),
            ] {
                let expected = Count::total(&own.map(Clone::clone));
                assert_eq!(found.reasons, expected.reasons, "{name} {end}");
                match expected.value {
                    Some(value) => assert!(near(found.value, value), "{name} {end}: {found:?}"),
                    None => assert_eq!(found.value, None, "{name} {end}"),
                }
            }
            let windows = [
                (
                    &one.p50.current,
                    &one.p95.current,
                    &kinds.mean.current,
                    &now,
                ),
                (
                    &one.p50.previous,
                    &one.p95.previous,
                    &kinds.mean.previous,
                    &before,
                ),
            ];
            for (at, (p50, p95, mean, reasons)) in windows.into_iter().enumerate() {
                for (group, found) in [("p50", p50), ("p95", p95)] {
                    let total = of(Metric::OperationSeconds, group);
                    let total = [&total.current, &total.previous][at];
                    let case = format!("{name} {end} {group}: {found:?} {total:?}");
                    assert_eq!(
                        (&found.reasons, &total.reasons),
                        (reasons, reasons),
                        "{case}"
                    );
                    assert_eq!(found.coverage, total.coverage, "{case}");
                    match total.value {
                        Some(value) => assert!(near(found.value, value), "{case}"),
                        None => assert_eq!(found.value, None, "{case}"),
                    }
                }
                let case = format!("{name} {end}: {mean:?}");
                let measured = at == 0 || !["since noon", "a new kind"].contains(&name);
                assert_eq!(mean.value.is_some(), measured, "{case}");
                assert_eq!(
                    (&mean.reasons, mean.coverage),
                    (reasons, p50.coverage),
                    "{case}"
                );
                // The Operations took these seconds by turns. The long one is a part of that where its hour was measured.
                if let Some(mean) = mean.value {
                    let long = at == 0 && !["holes", "a new kind"].contains(&name);
                    let expected = 443.5 / 4.0 + if long { 5000.0 / 144.0 } else { 0.0 };
                    // An hour or two have no whole rows.
                    let most = if name == "young" && at == 1 {
                        40.0
                    } else {
                        12.0
                    };
                    assert!((mean - expected).abs() < most, "{case}, not {expected}");
                }
            }
            let whole = now.is_empty() && before.is_empty();
            for time in [&one.p50, &one.p95, &kinds.mean] {
                assert_eq!(time.change.is_some(), whole, "{name}: {time:?}");
            }
        }
    }
}

/// The times of a window with gaps are those of the Operations that were measured in it, for each kind and for all of them.
async fn with_gaps(backend: Backend) {
    // Two kinds that are nothing alike, one Operation every 7 and every 20 minutes, and the seconds of each by turns.
    let every = |pace: i64, seconds: &[f64]| -> Vec<Ran> {
        let times = (at(START) + 200..at(NOW)).step_by(usize::try_from(pace).unwrap());
        let ran = times.zip(seconds.iter().cycle());
        ran.map(|(t, &seconds)| (t, seconds, "succeeded", OWN))
            .collect()
    };
    let check = every(420, &[20.0, 45.0, 45.0, 90.0, 200.0, 50.0, 25.0]);
    let create = every(1200, &[250.0, 700.0, 500.0]);
    let in_hole = at("2026-12-29T18:30:00Z");
    // This one finished in the gaps only, and that one in the period before.
    let hidden = [(in_hole, 3.0, "succeeded", OWN)];
    let past = [(at("2026-12-28T20:30:00Z"), 3.0, "succeeded", OWN)];
    let (day, before) = (at("2026-12-29T11:00:00Z"), at("2026-12-28T11:00:00Z"));
    let hole = (at("2026-12-29T18:00:00Z"), at("2026-12-29T19:00:00Z"));
    let whole = (0, 0);
    let missed = at("2026-12-29T14:20:17Z");
    let lost = [Reason::MissedScrapes];
    let began = at("2026-12-29T04:42:00Z");
    let start = [Reason::MissedScrapes, Reason::UnknownStart];
    for (name, first, down, now, previous) in [
        (
            "one scrape",
            START,
            &(|t| t == missed) as &dyn Fn(i64) -> bool,
            (whole, &lost[..]),
            ((0, 0), &[][..]),
        ),
        (
            "restarts",
            START,
            &|t| (t - at(START) - 1800).rem_euclid(10_800) < 120,
            (whole, &lost),
            (whole, &lost),
        ),
        (
            "a hole",
            START,
            &|t| (in_hole - 400..in_hole + 400).contains(&t),
            (hole, &lost),
            (whole, &[]),
        ),
        (
            "30 hours",
            "2026-12-29T04:42:00Z",
            &|_| false,
            (whole, &[]),
            ((0, began + 17), &start),
        ),
    ] {
        let world = World::new(first, down).one_epoch();
        let world = kind(world, "tasks.check", &check);
        let world = kind(world, "instance.create", &create);
        let world = kind(world, "synthetic.hidden", &hidden);
        let world = kind(world, "synthetic.past", &past);
        let query = about(true);
        let reply = backend.store(world).await.ask(&query).await;
        assert_eq!(reply.fault(&query), None);
        let kinds = list(&reply);
        let length = at(NOW) - day;
        let windows = [(day, now), (before, previous)];
        let of = |both: &Compared, window: usize| [&both.current, &both.previous][window].clone();
        for (window, (from, (gap, reasons))) in windows.into_iter().enumerate() {
            let measured = |ran: &[Ran]| -> Vec<f64> {
                let own = ran.iter().filter(|(t, ..)| {
                    (from..from + length).contains(t) && !(gap.0..gap.1).contains(t)
                });
                own.map(|one| one.1).collect()
            };
            let reasons: BTreeSet<Reason> = reasons.iter().copied().collect();
            let complete = reasons.is_empty();
            let assert_time = |what: &str, count: Count, expected: f64| {
                let case = format!("{name}, {window}, {what}, not {expected}: {count:?}");
                let error = (count.value.unwrap() - expected).abs();
                assert!(error <= 0.05 * expected, "{case}");
                assert_eq!(count.reasons, reasons, "{case}");
                assert_eq!(count.coverage == Coverage::Complete, complete, "{case}");
            };
            for (kind, ran) in [("tasks.check", &check), ("instance.create", &create)] {
                let one = named(kinds, kind);
                let took = measured(ran);
                let buckets = BOUNDS.map(|bound| {
                    let bound: f64 = bound.parse().unwrap();
                    (
                        bound,
                        took.iter().filter(|one| **one <= bound).count() as f64,
                    )
                });
                for (share, time) in [(0.5, &one.p50), (0.95, &one.p95)] {
                    let expected = quantile(share, buckets.to_vec()).unwrap();
                    assert_time(&format!("{kind} {share}"), of(time, window), expected);
                }
            }
            let all = [&check[..], &create, &hidden, &past].map(measured).concat();
            let mean = all.iter().sum::<f64>() / all.len() as f64;
            assert_time("the mean", of(&kinds.mean, window), mean);
        }
        // Nothing of this one was measured in the current window. What finished before the first scrape is not in the list.
        if name != "30 hours" {
            let past = named(kinds, "synthetic.past");
            let nothing = now.1.iter().copied().collect();
            assert!(past.p95.previous.value.is_some(), "{name}: {past:?}");
            assert_eq!(past.p95.current, Count::new(None, nothing), "{name}");
        }
        let hidden = kinds.found.iter().any(|one| one.kind == "synthetic.hidden");
        assert_eq!(hidden, name != "a hole");
        for one in &kinds.found {
            assert_eq!((one.p50.change, one.p95.change), (None, None), "{name}");
        }
        assert_eq!(kinds.mean.change, None);
    }
}

/// How the kinds of a fleet of some size are: 60 of them, most Operations of a few, half of these under ten seconds and some of
/// many minutes. There are 3500 in a day and a half.
fn shaped() -> Vec<(String, Vec<Ran>)> {
    let kinds: Vec<_> = (0..60_i64)
        .map(|i| format!("synthetic.kind-{i:02}"))
        .collect();
    let mut ran: Vec<Vec<Ran>> = vec![Vec::new(); kinds.len()];
    let start = at("2026-12-28T09:30:00Z");
    // A fixed row of numbers without any pattern that matters.
    let mut seed = 7_u64;
    let mut next = |most: u64| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) % most
    };
    for i in 0..4700_i64 {
        let of = if next(10) < 8 { next(5) } else { next(60) };
        let seconds = match next(100) {
            0..55 => 1 + next(9),
            55..95 => 10 + next(110),
            _ => 600 + next(2400),
        };
        let status = match next(100) {
            0..6 => "failed",
            6..8 => "cancelled",
            _ => "succeeded",
        };
        let node = Uuid::from_u128(u128::from(9 + next(4)));
        let one = (start + i * 37, seconds as f64, status, node);
        ran[usize::try_from(of).unwrap()].push(one);
    }
    kinds.into_iter().zip(ran).collect()
}

/// The list agrees with the Operations of the day themselves.
async fn real_shape(backend: Backend) {
    let mut world = World::new(START, |_| false).one_epoch();
    let all = shaped();
    for (name, ran) in &all {
        world = kind(world, name, ran);
    }
    let query = about(true);
    let reply = backend.store(world).await.ask(&query).await;
    assert_eq!(reply.fault(&query), None);
    let kinds = list(&reply);
    assert_eq!((kinds.found.len(), kinds.more), (20, true));
    assert_eq!(kinds.reasons, BTreeSet::new());
    let (start, end) = (
        reply.current.start.timestamp(),
        reply.current.end.timestamp(),
    );
    let day = |ran: &[Ran]| -> Vec<Ran> {
        let own = ran.iter().filter(|one| (start..end).contains(&one.0));
        own.copied().collect()
    };
    for one in &kinds.found {
        let (_, ran) = all.iter().find(|(name, _)| *name == one.kind).unwrap();
        let mut ran = day(ran);
        let failed = ran.iter().filter(|one| one.2 == "failed").count();
        for (found, expected) in [(&one.finished, ran.len()), (&one.failed, failed)] {
            let error = (found.current.value.unwrap() - expected as f64).abs();
            assert!(error <= 1.0 + 0.02 * expected as f64, "{expected}: {one:?}");
        }
        // The median is in the bucket that has the one in the middle, or beside it.
        ran.sort_by(|a, b| a.1.total_cmp(&b.1));
        let bucket = |seconds: f64| {
            BOUNDS
                .iter()
                .position(|bound| seconds <= bound.parse().unwrap())
                .unwrap()
        };
        let middle = bucket(ran[ran.len() / 2].1);
        let found = bucket(one.p50.current.value.unwrap());
        assert!(found.abs_diff(middle) <= 1, "{middle}: {one:?}");
    }
    let every: Vec<_> = all.iter().flat_map(|(_, ran)| day(ran)).collect();
    let mean = every.iter().map(|one| one.1).sum::<f64>() / every.len() as f64;
    let found = kinds.mean.current.value.unwrap();
    assert!((found - mean).abs() < 0.03 * mean, "{found} is not {mean}");
}

/// Until the first scrape of a new hour nothing is known about it, so a window that ends there is not whole: it has no time, and
/// the reason is the one that the totals have. From that scrape on it has its times again.
async fn first_scrapes(backend: Backend) {
    // Each window can be scraped at another second of the minute. The second changes between the windows.
    let between = at("2026-12-29T10:30:00Z");
    for (before, now) in [(17, 17), (17, 3), (3, 17)] {
        let minutes = (at(START)..at(NOW)).step_by(60);
        let scrapes = minutes.map(|t| t + if t < between { before } else { now });
        let world = World {
            scrapes: scrapes.collect(),
            series: Vec::new(),
        };
        let source = backend.store(four_in(world)).await;
        for past in [0, 2, 3, 5, 16, 17, 30] {
            let query = Query {
                end: DateTime::from_timestamp(at("2026-12-30T10:00:00Z") + past, 0).unwrap(),
                ..about(true)
            };
            let reply = source.ask(&query).await;
            assert_eq!(reply.fault(&query), None);
            let kinds = list(&reply);
            let expected = ["instance.create", "tool.update", "process.start", "other"];
            assert_eq!(kinds.found.len(), expected.len());
            let pending = [before, now].map(|first| past > 0 && past < first);
            let totals = reply.series.iter();
            let totals = totals.filter(|one| one.metric == Metric::OperationSeconds);
            for total in totals {
                let found = [&total.previous, &total.current];
                let found = found.map(|count| count.reasons.contains(&Reason::Pending));
                assert_eq!(found, pending, "{past} s: {total:?}");
            }
            let times = kinds.found.iter().flat_map(|one| [&one.p50, &one.p95]);
            for time in times.chain([&kinds.mean]) {
                let case = format!("scraped at {before} and {now}, {past} s: {time:?}");
                for (count, pending) in [&time.previous, &time.current].into_iter().zip(pending) {
                    if pending {
                        let gap = Count::new(None, BTreeSet::from([Reason::Pending]));
                        assert_eq!(*count, gap, "{case}");
                    } else {
                        assert_eq!(count.coverage, Coverage::Complete, "{case}");
                    }
                }
                assert_eq!(time.change.is_some(), pending == [false; 2], "{case}");
            }
            // The slowest of those with as many failures is first only while it is known how slow they are.
            if !pending[1] {
                assert_eq!(names(kinds), expected);
            }
        }
    }
}

/// The first scrape of an hour takes no time from a window that misses more than that: what was measured stays.
#[tokio::test]
async fn dashboard_keeps_the_times_of_a_window_with_a_gap_when_an_hour_begins() {
    let missed = at("2026-12-29T14:20:17Z");
    let world = four_in(World::new(START, |t| t == missed));
    let query = Query {
        end: "2026-12-30T10:00:05Z".parse().unwrap(),
        ..about(true)
    };
    let reply = Backend::StandIn.store(world).await.ask(&query).await;
    assert_eq!(reply.fault(&query), None);
    let kinds = list(&reply);
    let create = named(kinds, "instance.create");
    for (time, expected) in [(&create.p50, 450.0), (&create.p95, 585.0)] {
        assert!((time.current.value.unwrap() - expected).abs() < 1.0);
    }
    for time in [&create.p50, &create.p95, &kinds.mean] {
        let gaps = BTreeSet::from([Reason::MissedScrapes, Reason::Pending]);
        assert_eq!(time.current.reasons, gaps, "{time:?}");
        assert_eq!(time.current.coverage, Coverage::Incomplete);
        let pending = Count::new(None, BTreeSet::from([Reason::Pending]));
        assert_eq!((&time.previous, time.change), (&pending, None));
    }
}

#[tokio::test]
async fn dashboard_knows_no_time_of_a_window_before_the_first_scrape_of_its_last_hour() {
    first_scrapes(Backend::StandIn).await;
}

#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_knows_no_time_before_the_same_scrape_with_a_real_prometheus() {
    first_scrapes(Backend::Prometheus).await;
}

#[tokio::test]
async fn dashboard_lists_the_kinds_with_most_failures_and_then_the_slowest() {
    listed(Backend::StandIn).await;
}

#[tokio::test]
async fn dashboard_tells_a_part_of_the_fleet_no_kind_and_no_time_of_others() {
    limited(Backend::StandIn).await;

    // Whoever reaches no machine gets an empty list, and nothing is asked about any kind.
    let (url, asked) = stand_in(four()).await;
    let mut nowhere = about(false);
    nowhere.reach.machines.clear();
    nowhere.reach.projects = vec![7];
    let reply = answer(&url, &nowhere, PATIENCE).await;
    assert_eq!(reply.fault(&nowhere), None);
    let empty = OperationKinds::gap(&nowhere, Reason::Unavailable);
    assert_eq!((list(&reply), empty.reasons.len()), (&empty, 0));
    let about_kinds = |asked: &String| asked.contains(OPERATIONS) || asked.contains(HISTOGRAM);
    assert!(!asked.lock().unwrap().iter().any(about_kinds));
}

#[tokio::test]
async fn dashboard_says_the_same_of_a_kind_as_its_totals_also_of_a_window_with_a_gap() {
    alike(Backend::StandIn).await;
}

#[tokio::test]
async fn dashboard_gives_the_times_of_what_was_measured_in_a_window_with_gaps() {
    with_gaps(Backend::StandIn).await;
}

#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_gives_the_same_times_of_a_window_with_gaps_with_a_real_prometheus() {
    with_gaps(Backend::Prometheus).await;
}

#[tokio::test]
async fn dashboard_agrees_with_the_operations_of_a_day() {
    real_shape(Backend::StandIn).await;
}

#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_lists_the_same_kinds_with_a_real_prometheus() {
    futures::join!(listed(Backend::Prometheus), limited(Backend::Prometheus));
}

#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_says_the_same_of_a_kind_with_a_real_prometheus() {
    alike(Backend::Prometheus).await;
}

#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_agrees_with_the_operations_of_a_day_with_a_real_prometheus() {
    real_shape(Backend::Prometheus).await;
}

/// The list ends after 20 and says whether the caller may see more. Those that it may not see are no more.
#[tokio::test]
async fn dashboard_lists_twenty_kinds_of_those_the_caller_reaches() {
    let mut world = World::new(START, |_| false).one_epoch();
    // The later, the more failures. The last one ran elsewhere only.
    for i in 1..=21_usize {
        let node = if i == 21 { OTHERS } else { OWN };
        let ran = both([i, i], [0, i], 3.0, node);
        world = kind(world, &format!("synthetic.{i:02}"), &ran);
    }
    let named = |last: usize, first: usize| -> Vec<String> {
        (first..=last)
            .rev()
            .map(|i| format!("synthetic.{i:02}"))
            .collect()
    };
    for (fleet, others, expected, more) in [
        (true, false, named(21, 2), true),
        (false, false, named(20, 1), false),
        // What is no kind of its own takes no place from one that is, however often it failed.
        (true, true, named(21, 2), true),
        (false, true, named(20, 1), true),
    ] {
        let mut world = world.clone();
        if others {
            world = kind(world, "other", &both([40, 40], [40, 40], 3.0, OWN));
        }
        let query = about(fleet);
        let reply = Backend::StandIn.store(world).await.ask(&query).await;
        assert_eq!(reply.fault(&query), None);
        assert_eq!(
            (names(list(&reply)), list(&reply).more),
            (expected.iter().map(|name| &**name).collect(), more)
        );
    }
}

/// A kind that ran for the first time takes nothing from the mean of the others, but for what it began with. Its own times are
/// those of what was seen of it, and say that the window is not whole for it.
#[tokio::test]
async fn dashboard_keeps_the_mean_when_a_kind_is_new() {
    let old = both([10, 10], [0, 0], 3.0, OWN);
    let created = at("2026-12-29T20:30:00Z");
    // The first scrape that has the kind finds it at zero, or already with its first Operation.
    for (first, reasons) in [
        (created + 90, vec![]),
        (created - 5, vec![Reason::UnknownStart]),
    ] {
        let ran = [
            (first, 3.0, "succeeded", OWN),
            (created + 900, 3.0, "failed", OWN),
        ];
        let world = kind(
            World::new(START, |_| false).one_epoch(),
            "node.converge",
            &old,
        );
        let world = numbers(world, "tool.update", created, &ran);
        let world = times(world, "tool.update", created, &ran);
        let query = about(true);
        let reply = Backend::StandIn.store(world).await.ask(&query).await;
        assert_eq!(reply.fault(&query), None);
        let kinds = list(&reply);
        assert_eq!(names(kinds), ["tool.update", "node.converge"]);
        let mean = &kinds.mean.current;
        assert!((mean.value.unwrap() - 3.0).abs() < 0.05, "{mean:?}");
        assert_eq!(mean.reasons, reasons.iter().copied().collect());
        assert_eq!(kinds.mean.change.is_some(), reasons.is_empty());
        let new = named(kinds, "tool.update");
        let mut partly = BTreeSet::from([Reason::Absent]);
        partly.extend(&reasons);
        for (time, expected) in [(&new.p50, 3.0), (&new.p95, 4.8)] {
            assert!((time.current.value.unwrap() - expected).abs() < 0.05);
            assert_eq!(time.current.reasons, partly);
            assert_eq!((time.previous.value, time.change), (None, None));
        }
        assert!(new.failed.current.value.unwrap() > 0.9);
        assert_eq!(
            new.failed.previous,
            Count::new(None, BTreeSet::from([Reason::Absent]))
        );
        assert_known(
            "the old kind",
            &named(kinds, "node.converge").p95,
            [4.8, 4.8],
        );
    }
}

/// Nothing compares across a restore that no hour shows, and a kind that did not run in a window took no time in it.
#[tokio::test]
async fn dashboard_compares_no_kind_across_a_restore() {
    // The previous window ends at 10:42:05, and the current one starts at 11:00.
    let restore = at("2026-12-29T10:50:00Z");
    let ran = both([10, 10], [2, 2], 3.0, OWN);
    let world = restored(World::new(START, |_| false), "node.converge", restore, &ran);
    let query = about(true);
    let reply = Backend::StandIn.store(world).await.ask(&query).await;
    assert_eq!(reply.fault(&query), None);
    let kinds = list(&reply);
    let one = named(kinds, "node.converge");
    for both in [&one.finished, &one.failed, &one.p50, &one.p95, &kinds.mean] {
        assert_eq!(both.current.coverage, Coverage::Complete, "{both:?}");
        assert_eq!(both.previous.coverage, Coverage::Complete, "{both:?}");
        assert_eq!(both.change, None);
    }

    let world = World::new(START, |_| false).one_epoch();
    let world = kind(world, "node.converge", &both([10, 0], [2, 0], 3.0, OWN));
    let reply = Backend::StandIn.store(world).await.ask(&query).await;
    assert_eq!(reply.fault(&query), None);
    let one = named(list(&reply), "node.converge");
    assert_eq!(one.finished.current, Count::new(Some(0.0), BTreeSet::new()));
    let nothing = Count::new(None, BTreeSet::from([Reason::NoEvents]));
    assert_eq!(
        (&one.p50.current, &list(&reply).mean.current),
        (&nothing, &nothing)
    );
}

/// One query for each counter and window has all of it. A limited caller's names its machines and reads no time.
#[tokio::test]
async fn dashboard_asks_once_for_each_window_of_the_kinds() {
    let (url, asked) = stand_in(four()).await;
    for period in [Period::Day, Period::Week, Period::Month] {
        for fleet in [true, false] {
            let query = Query {
                period,
                ..about(fleet)
            };
            let reply = answer(&url, &query, PATIENCE).await;
            assert_eq!(reply.fault(&query), None);
            let asked = std::mem::take(&mut *asked.lock().unwrap());
            let by_kind = asked.iter().filter(|one| one.contains("by (kind"));
            let (times, numbers): (Vec<_>, Vec<_>) =
                by_kind.partition(|one| one.contains(HISTOGRAM));
            assert_eq!((numbers.len(), times.len()), (2, if fleet { 2 } else { 0 }));
            let node = format!("node=\"{OWN}\"");
            for expression in numbers {
                let selectors = expression.matches(OPERATIONS).count();
                let own = expression.matches(&node).count();
                assert_eq!(own, if fleet { 0 } else { selectors }, "{expression}");
            }
            assert_eq!(asked.iter().any(|one| one.contains(HISTOGRAM)), fleet);
        }
    }
}

/// What cannot be read by kind is a gap with its reason. It takes nothing from the totals or from the other counter.
#[tokio::test]
async fn dashboard_tells_kinds_it_could_not_read_from_none() {
    for (fails, expected) in [
        (&[OPERATIONS][..], 4),
        (&[HISTOGRAM], 4),
        (&[OPERATIONS, HISTOGRAM], 0),
    ] {
        let (inner, _) = stand_in(four()).await;
        let client = hardened_client(PATIENCE, PATIENCE).build().unwrap();
        let partly = get(async move |uri: axum::http::Uri, Params(p): Parameters| {
            let query = p.get("query").map_or("", String::as_str);
            if query.contains("by (kind") && fails.iter().any(|name| query.contains(name)) {
                return (StatusCode::INTERNAL_SERVER_ERROR, Vec::new());
            }
            let answer = client.get(format!("{inner}{uri}")).send().await.unwrap();
            (StatusCode::OK, answer.bytes().await.unwrap().to_vec())
        });
        let url = serve(Router::new().fallback(partly)).await;
        let query = about(true);
        let reply = answer(&url, &query, PATIENCE).await;
        assert_eq!(reply.fault(&query), None);
        let operations = [Metric::Operations, Metric::OperationSeconds];
        let totals = reply.series.iter();
        let totals: Vec<_> = totals
            .filter(|one| operations.contains(&one.metric))
            .collect();
        assert_eq!(totals.len(), 5);
        for total in totals {
            assert_eq!(total.current.coverage, Coverage::Complete, "{total:?}");
        }
        let kinds = list(&reply);
        assert_eq!(kinds.reasons, BTreeSet::from([Reason::Unavailable]));
        assert_eq!((kinds.found.len(), kinds.more), (expected, false));
        let unknown = Compared::gap(Reason::Unavailable);
        let (numbers, times) = (fails.contains(&OPERATIONS), fails.contains(&HISTOGRAM));
        assert_eq!(kinds.mean == unknown, times);
        for one in &kinds.found {
            assert_eq!(
                [one.finished == unknown, one.failed == unknown],
                [numbers; 2]
            );
            assert_eq!([one.p50 == unknown, one.p95 == unknown], [times; 2]);
        }
        if expected > 0 {
            assert_eq!(kinds.found.last().unwrap().kind, "other");
        }
    }
}

/// The kinds of a whole month fit into one answer of Prometheus, though they ran all the time. The counters began with it.
#[tokio::test]
async fn dashboard_reads_the_kinds_of_a_month() {
    let mut world = World::new("2026-11-30T23:00:00Z", |_| false).one_epoch();
    let month = (at("2026-12-01T00:00:00Z")..at(NOW)).step_by(1500);
    for (i, (name, _)) in (0..).zip(shaped()) {
        // A few kinds ran in every hour, and the others once in a while.
        let every = if i < 5 { 1 } else { 40 };
        let ran = month
            .clone()
            .enumerate()
            .filter(|(at, _)| (at + i) % every == 0);
        let ran = ran.map(|(at, t)| {
            let status = if at % 7 == 0 { "failed" } else { "succeeded" };
            (t + 13 * i64::try_from(i).unwrap(), 3.0, status, OWN)
        });
        world = numbers(world, &name, 0, &ran.collect::<Vec<_>>());
    }
    let query = Query {
        period: Period::Month,
        ..about(false)
    };
    let reply = Backend::StandIn.store(world).await.ask(&query).await;
    assert_eq!(reply.fault(&query), None);
    let kinds = list(&reply);
    assert_eq!(
        (kinds.found.len(), kinds.more, &kinds.reasons),
        (20, true, &BTreeSet::new())
    );
    let one = &kinds.found[0];
    assert_eq!(one.finished.current.coverage, Coverage::Complete, "{one:?}");
    assert_eq!(one.finished.previous.value, None);
    assert_eq!(one.finished.change, None);
}
