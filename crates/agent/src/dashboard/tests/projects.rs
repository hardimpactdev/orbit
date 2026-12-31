//! Which Projects an answer names, and what it says of each.

use orbit_proto::dashboard::Projects;

use super::*;

const TASKS: &str = "orbit_task_results_total";
const START: &str = "2026-12-28T09:00:00Z";

/// A question about the last day of the whole `fleet`, or of `projects` alone.
fn about(fleet: bool, projects: &[i64]) -> Query {
    Query {
        scope: Scope::Granted,
        reach: Reach {
            fleet,
            projects: projects.to_vec(),
            ..Reach::default()
        },
        ..query(PROJECT, Period::Day)
    }
}

/// Counts of `project` in each window, all of them at one time of each.
fn counts(world: World, name: &str, result: &str, project: i64, [before, now]: [f64; 2]) -> World {
    let (first, then) = (at("2026-12-28T15:30:00Z"), at("2026-12-29T18:30:00Z"));
    let labels = format!("epoch=\"e2\",project_id=\"{project}\",result=\"{result}\"");
    world.with(name, &labels, move |t| {
        let past = |time, count| if t >= time { count } else { 0.0 };
        Some(past(first, before) + past(then, now))
    })
}

/// The tasks and deploys of `project` that went well. For each of them five others did not.
fn done(mut world: World, project: i64, tasks: [f64; 2], deploys: [f64; 2]) -> World {
    for (name, good, bad, both) in [
        (TASKS, "completed", "cancelled", tasks),
        (DEPLOYS, "succeeded", "failed", deploys),
    ] {
        world = counts(world, name, good, project, both);
        world = counts(world, name, bad, project, both.map(|count| count * 5.0));
    }
    world
}

/// Project 7 did most of all in the last window, 9 most in the one before, and 8 little in either. Project 6 did nothing.
fn three() -> World {
    let world = World::new(START, |_| false).one_epoch();
    let world = done(world, 6, [0.0, 0.0], [0.0, 0.0]);
    let world = done(world, 7, [2.0, 6.0], [4.0, 3.0]);
    let world = done(world, 8, [1.0, 0.0], [0.0, 1.0]);
    done(world, 9, [20.0, 5.0], [10.0, 0.0])
}

fn ids(projects: &Projects) -> Vec<i64> {
    projects.found.iter().map(|one| one.id).collect()
}

fn close(value: f64, expected: f64) -> bool {
    (value - expected).abs() < 0.05 * expected.max(0.001)
}

/// `one` counted `now` after `before`, all of it observed.
fn assert_counted(one: &Compared, before: f64, now: f64) {
    for (count, expected) in [(&one.previous, before), (&one.current, now)] {
        assert_eq!(count.coverage, Coverage::Complete, "{one:?}");
        assert!(close(count.value.unwrap(), expected), "{one:?}");
    }
    let change = one.change.unwrap();
    assert!((change.difference - (now - before)).abs() < 0.5, "{one:?}");
    match change.ratio {
        None => assert_eq!(before, 0.0),
        Some(ratio) => assert!((ratio - (now / before - 1.0)).abs() < 0.05, "{one:?}"),
    }
}

/// What was counted of each Project in both windows, those with most first.
async fn named(backend: Backend) {
    let source = backend.store(three()).await;
    let query = about(true, &[6, 7, 8, 9]);
    let reply = source.ask(&query).await;
    assert_eq!(reply.fault(&query), None);
    let projects = &reply.projects;
    assert_eq!((ids(projects), projects.more), (vec![7, 9, 8], false));
    assert_eq!(projects.reasons, BTreeSet::new());
    for (one, tasks, deploys) in [
        (&projects.found[0], [2.0, 6.0], [4.0, 3.0]),
        (&projects.found[1], [20.0, 5.0], [10.0, 0.0]),
        (&projects.found[2], [1.0, 0.0], [0.0, 1.0]),
    ] {
        assert_counted(&one.completed_tasks, tasks[0], tasks[1]);
        assert_counted(&one.succeeded_deploys, deploys[0], deploys[1]);
    }

    // One that the Hub no longer has is not named, and the totals of the fleet keep what it counted.
    let query = about(true, &[6, 7, 8]);
    let without = source.ask(&query).await;
    assert_eq!(without.fault(&query), None);
    assert_eq!(ids(&without.projects), [7, 8]);
    assert_eq!(without.series, reply.series);
    let completed = &group(&without, "completed").current;
    assert!(close(completed.value.unwrap(), 11.0), "{completed:?}");
}

/// A caller with access to one of three Projects gets that one, and what the others did is nowhere in the answer.
async fn limited(backend: Backend) {
    let source = backend.store(three()).await;
    let query = about(false, &[8]);
    let reply = source.ask(&query).await;
    assert_eq!(reply.fault(&query), None);
    assert_eq!(
        (ids(&reply.projects), reply.projects.more),
        (vec![8], false)
    );
    assert_counted(&reply.projects.found[0].completed_tasks, 1.0, 0.0);
    // It is what the answer is without the others.
    let alone = done(
        World::new(START, |_| false).one_epoch(),
        8,
        [1.0, 0.0],
        [0.0, 1.0],
    );
    assert_eq!(reply, backend.store(alone).await.ask(&query).await);

    let nothing = about(false, &[]);
    let reply = source.ask(&nothing).await;
    assert_eq!(reply.fault(&nothing), None);
    assert_eq!(reply.projects, Projects::default());
}

/// Whatever keeps the total of one Project from being complete says the same of it in the list: both read the same counters by
/// the same rules, the one with a query for each probe and the other with one for each window.
async fn alike(backend: Backend) {
    let (missed, down) = (at("2026-12-29T14:20:17Z"), at("2026-12-29T16:10:00Z"));
    let holes = move |t: i64| t == missed || (down..down + 900).contains(&t);
    let whole = |_: i64| false;
    let steady = |t: i64| Some((t - at(START)) as f64 / 600.0);
    let since = |from: &'static str, base: f64| {
        move |t: i64| (t >= at(from)).then(|| base + (t - at(from)) as f64 / 600.0)
    };
    let labels = |result: &str| format!("epoch=\"e2\",project_id=\"7\",result=\"{result}\"");
    let world = |down: &dyn Fn(i64) -> bool| World::new(START, down).one_epoch();
    let (tasks, deploys) = (labels("completed"), labels("succeeded"));
    let back = |t: i64| {
        steady(t).map(|n| {
            if t < at("2026-12-29T20:20:00Z") {
                n
            } else {
                n - 50.0
            }
        })
    };
    let reset = Some(Reason::Reset);
    for (name, world, reason) in [
        (
            "whole",
            world(&whole)
                .with(TASKS, &tasks, steady)
                .with(DEPLOYS, &deploys, steady),
            None,
        ),
        (
            "holes",
            world(&holes)
                .with(TASKS, &tasks, steady)
                .with(DEPLOYS, &deploys, steady),
            Some(Reason::MissedScrapes),
        ),
        (
            "new in the hour in progress",
            world(&whole)
                .with(TASKS, &tasks, since("2026-12-30T10:10:00Z", 0.0))
                .with(DEPLOYS, &deploys, since("2026-12-30T10:10:00Z", 40.0)),
            Some(Reason::Absent),
        ),
        (
            "a reset",
            world(&whole)
                .with(TASKS, &tasks, back)
                .with(DEPLOYS, &deploys, back),
            reset,
        ),
    ] {
        let source = backend.store(world).await;
        for end in [NOW, "2026-12-30T10:00:00Z"] {
            let query = Query {
                end: end.parse().unwrap(),
                ..query(PROJECT, Period::Day)
            };
            let reply = source.ask(&query).await;
            assert_eq!(reply.fault(&query), None, "{name}");
            let [one] = &*reply.projects.found else {
                // It is not there before anything was counted.
                assert!(name.starts_with("new") && end != NOW, "{name}: {reply:?}");
                continue;
            };
            for (group_name, listed) in [
                ("completed", &one.completed_tasks),
                ("succeeded", &one.succeeded_deploys),
            ] {
                let total = group(&reply, group_name);
                let total = Compared {
                    current: total.current.clone(),
                    previous: total.previous.clone(),
                    change: total.change,
                };
                assert_eq!(*listed, total, "{name} {end}");
                let found = &listed.current.reasons;
                assert!(
                    reason.is_none_or(|one| found.contains(&one)),
                    "{name}: {listed:?}"
                );
            }
            if name.starts_with("new") {
                // What was not observed is no zero.
                let unknown = Count::new(None, BTreeSet::from([Reason::Absent]));
                assert_eq!(one.completed_tasks.previous, unknown);
                assert_eq!(one.completed_tasks.change, None);
            }
        }
    }
}

#[tokio::test]
async fn dashboard_names_the_projects_with_most_first() {
    named(Backend::StandIn).await;
}

#[tokio::test]
async fn dashboard_names_no_project_of_others() {
    limited(Backend::StandIn).await;
}

#[tokio::test]
async fn dashboard_says_the_same_of_a_project_as_its_totals() {
    alike(Backend::StandIn).await;
}

#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_names_the_same_projects_with_a_real_prometheus() {
    futures::join!(
        named(Backend::Prometheus),
        limited(Backend::Prometheus),
        alike(Backend::Prometheus)
    );
}

/// The list ends after 20, and says whether the caller may see more. Those that it may not see are no more.
#[tokio::test]
async fn dashboard_names_twenty_projects_of_those_the_caller_has() {
    let mut world = World::new(START, |_| false).one_epoch();
    for project in 1..=21_i64 {
        // The later, the more. Projects 1 and 2 did as much in this window, and 2 more in the one before.
        let now = project.max(2) as f64;
        world = done(world, project, [project as f64, now], [0.0, 0.0]);
    }
    let source = Backend::StandIn.store(world).await;
    let all: Vec<_> = (1..=21).collect();
    for (fleet, reached, first, last, more) in [
        (true, &all[..], 21, 2, true),
        (false, &all[..], 21, 2, true),
        (false, &all[..20], 20, 1, false),
        (true, &all[1..], 21, 2, false),
    ] {
        let query = about(fleet, reached);
        let reply = source.ask(&query).await;
        assert_eq!(reply.fault(&query), None);
        let expected: Vec<_> = (last..=first).rev().collect();
        assert_eq!(
            (ids(&reply.projects), reply.projects.more),
            (expected, more)
        );
    }
}

/// One query for each counter and window has all of it, and names no Project but the caller's.
#[tokio::test]
async fn dashboard_asks_once_for_each_window_of_the_projects() {
    let (url, asked) = stand_in(three()).await;
    for period in [Period::Day, Period::Week, Period::Month] {
        for (fleet, reached, ids) in [
            (true, &[6, 7, 8, 9][..], "project_id=~\"6|7|8|9\""),
            (false, &[7, 8], "project_id=~\"7|8\""),
        ] {
            let query = Query {
                period,
                ..about(fleet, reached)
            };
            answer(&url, &query, PATIENCE).await;
            let asked = std::mem::take(&mut *asked.lock().unwrap());
            for (name, result) in [(TASKS, "completed"), (DEPLOYS, "succeeded")] {
                let own = asked.iter().filter(|one| one.contains(name));
                let own: Vec<_> = own.filter(|one| one.contains("by (project_id)")).collect();
                assert_eq!(own.len(), 2, "{own:?}");
                for expression in own {
                    let selectors = expression.matches(name).count();
                    for label in [ids, &format!("result=\"{result}\"")] {
                        assert_eq!(expression.matches(label).count(), selectors, "{expression}");
                    }
                }
            }
        }
    }
    answer(&url, &about(true, &[]), PATIENCE).await;
    assert!(
        !asked
            .lock()
            .unwrap()
            .iter()
            .any(|one| one.contains("by (project_id)"))
    );
}

/// What cannot be read by Project is a gap with its reason. It takes nothing from the totals or from the other counter.
#[tokio::test]
async fn dashboard_tells_projects_it_could_not_read_from_none() {
    for (fails, listed) in [(&[TASKS][..], vec![7, 8]), (&[TASKS, DEPLOYS], vec![])] {
        let (inner, _) = stand_in(three()).await;
        let client = hardened_client(PATIENCE, PATIENCE).build().unwrap();
        let partly = get(async move |uri: axum::http::Uri, Params(p): Parameters| {
            let query = p.get("query").map_or("", String::as_str);
            if query.contains("by (project_id)") && fails.iter().any(|name| query.contains(name)) {
                return (StatusCode::INTERNAL_SERVER_ERROR, Vec::new());
            }
            let answer = client.get(format!("{inner}{uri}")).send().await.unwrap();
            (StatusCode::OK, answer.bytes().await.unwrap().to_vec())
        });
        let url = serve(Router::new().fallback(partly)).await;
        let query = about(true, &[6, 7, 8]);
        let reply = answer(&url, &query, PATIENCE).await;
        assert_eq!(reply.fault(&query), None);
        for name in ["completed", "cancelled", "succeeded", "failed"] {
            assert_eq!(group(&reply, name).current.coverage, Coverage::Complete);
        }
        let projects = &reply.projects;
        assert_eq!(projects.reasons, BTreeSet::from([Reason::Unavailable]));
        assert_eq!((ids(projects), projects.more), (listed, false));
        let unknown = Count::new(None, BTreeSet::from([Reason::Unavailable]));
        for one in &projects.found {
            let tasks = &one.completed_tasks;
            assert_eq!((&tasks.current, &tasks.previous), (&unknown, &unknown));
            assert_eq!(tasks.change, None);
            assert_eq!(one.succeeded_deploys.current.coverage, Coverage::Complete);
        }
    }
    // A fleet whose Projects got nothing done has none, and that is no gap.
    let world = done(
        World::new(START, |_| false).one_epoch(),
        6,
        [0.0; 2],
        [0.0; 2],
    );
    let query = about(true, &[6]);
    let reply = Backend::StandIn.store(world).await.ask(&query).await;
    assert_eq!(reply.projects, Projects::default());
}
