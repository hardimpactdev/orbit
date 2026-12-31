//! What a question about all that a caller has access to finds, for the whole fleet and for a part of it.

use orbit_proto::dashboard::Omission;

use super::*;

const TASKS: &str = "orbit_task_results_total";
const DELIVERIES: &str = "orbit_merge_to_production_seconds_bucket";
const SECONDS: &str = "orbit_operation_duration_seconds_bucket";
const TOKENS: &str = "orbit_task_tokens_total";
const UNATTRIBUTED: &str = "orbit_task_unattributed_tokens_total";
const START: &str = "2026-12-28T09:00:00Z";

/// A question about the last day of the whole `fleet`, or of Project 7 and the node of [`NODE`].
fn granted(fleet: bool) -> Query {
    let one = query(NODE, Period::Day);
    Query {
        scope: Scope::Granted,
        reach: Reach {
            fleet,
            projects: if fleet { vec![] } else { vec![7] },
            ..one.reach.clone()
        },
        ..one
    }
}

/// A counter that goes up by one every `pace` seconds.
fn every(pace: i64) -> impl Fn(i64) -> Option<f64> {
    move |t| Some(((t - at(START)) / pace) as f64)
}

/// The histogram of the merges of `project`: `count` gives the samples of a bucket by how many of ten merges it has.
fn merges<F: Fn(i64) -> Option<f64>>(
    mut world: World,
    project: i64,
    count: impl Fn(i32) -> F,
) -> World {
    for (bound, of_ten) in [("300", 0), ("600", 5), ("3600", 10), ("+Inf", 10)] {
        let labels = format!("epoch=\"e2\",project_id=\"{project}\",le=\"{bound}\"");
        world = world.with(DELIVERIES, &labels, count(of_ten));
    }
    world
}

/// Two Projects, two nodes and an Operation on both, each at its own pace.
fn fleet() -> World {
    let mut world = World::new(START, |_| false).one_epoch();
    for (project, pace) in [(7, 600), (8, 60)] {
        for (name, result, times) in [
            (DEPLOYS, "succeeded", 1),
            (DEPLOYS, "failed", 2),
            (TASKS, "completed", 1),
            (TASKS, "cancelled", 4),
        ] {
            let labels = format!("epoch=\"e2\",project_id=\"{project}\",result=\"{result}\"");
            world = world.with(name, &labels, every(pace * times));
        }
        // Of ten merges five took up to 10 minutes and all of them an hour at most. Project 9 has the series and no merge.
        world = merges(world, project, move |of_ten| {
            let tens = every(pace * 10);
            move |t| Some(tens(t)? * f64::from(of_ten))
        });
    }
    world = merges(world, 9, |_| |_| Some(0.0));
    let (own, other) = (
        Uuid::from_u128(9).to_string(),
        Uuid::from_u128(10).to_string(),
    );
    for (node, pace) in [(&*own, 1200), (&*other, 120), ("*", 240)] {
        for (status, times) in [("succeeded", 1), ("failed", 2), ("cancelled", 3)] {
            let labels =
                format!("epoch=\"e2\",kind=\"node.converge\",node=\"{node}\",status=\"{status}\"");
            world = world.with(OPERATIONS, &labels, every(pace * times));
        }
    }
    // Of ten Operations five took up to 5 seconds, nine up to 15 and one longer than any bound.
    for (bound, of_ten) in [("1.0", 0), ("5.0", 5), ("15.0", 9), ("+Inf", 10)] {
        let labels = format!("epoch=\"e2\",kind=\"node.converge\",le=\"{bound}\"");
        let tens = every(600);
        world = world.with(SECONDS, &labels, move |t| {
            Some(tens(t)? * f64::from(of_ten))
        });
    }
    for (model, pace) in [("large", 60), ("small", 120)] {
        for kind in ["input", "output", "other_input", "other_output"] {
            let labels =
                format!("epoch=\"e2\",provider=\"synthetic\",model=\"{model}\",type=\"{kind}\"");
            world = world.with(TOKENS, &labels, every(pace));
        }
    }
    for kind in ["input", "output", "other_input", "other_output"] {
        world = world.with(
            UNATTRIBUTED,
            &format!("epoch=\"e2\",type=\"{kind}\""),
            every(600),
        );
    }
    world
}

async fn outcomes(backend: Backend) {
    let source = backend.store(fleet()).await;
    let (all, own) = (granted(true), granted(false));
    let (whole, part) = futures::join!(source.ask(&all), source.ask(&own));
    // The current window has 23 hours, 42 minutes and 5 seconds.
    let expect = |reply: &Reply, metric, group: &str, paces: &[i64]| {
        let found = reply.series.iter();
        let mut found = found.filter(|one| one.metric == metric && one.group == group);
        let series = found.next().unwrap();
        let expected: f64 = paces.iter().map(|pace| 85_325.0 / *pace as f64).sum();
        let value = series.current.value.unwrap();
        assert!(
            (value - expected).abs() < 1.0 + expected * 0.01,
            "{metric:?} {group}: {value} is not {expected}"
        );
        assert_eq!(series.current.coverage, Coverage::Complete);
        assert!(series.change.is_some());
        assert_eq!(series.buckets.len(), 24);
    };
    for (query, reply) in [(&all, &whole), (&own, &part)] {
        assert_eq!(reply.fault(query), None);
    }
    for (metric, group, times) in [
        (Metric::ProductionDeploys, "succeeded", 1),
        (Metric::ProductionDeploys, "failed", 2),
        (Metric::DeliveredMerges, "matched", 1),
        (Metric::TaskResults, "completed", 1),
        (Metric::TaskResults, "cancelled", 4),
    ] {
        expect(&part, metric, group, &[600 * times]);
        expect(&whole, metric, group, &[600 * times, 60 * times]);
    }
    for (status, times) in [("succeeded", 1), ("failed", 2), ("cancelled", 3)] {
        expect(&part, Metric::Operations, status, &[1200 * times]);
        let paces = [1200, 120, 240].map(|pace| pace * times);
        expect(&whole, Metric::Operations, status, &paces);
    }

    // What names no single Project or node is left out for a part of the fleet, and said to be.
    assert_eq!(whole.omitted, []);
    assert_eq!(
        part.omitted,
        [
            Omission::MultiNodeOperations,
            Omission::OperationSeconds,
            Omission::Tokens
        ]
    );
    assert_eq!(part.series.len(), 10);
    assert_eq!(part.models, None);
    let models = whole.models.as_ref().unwrap();
    assert_eq!(models.reasons, BTreeSet::new());
    let models = &models.found;
    for kind in Metric::Tokens.groups() {
        expect(&whole, Metric::Tokens, kind, &[60, 120]);
        expect(&whole, Metric::UnattributedTokens, kind, &[600]);
    }
    let names: Vec<_> = models.iter().map(|one| &*one.model).collect();
    assert_eq!(names, ["large", "small"]);
    for (model, expected) in models.iter().zip([5688.0, 2844.0]) {
        let value = model.current.value.unwrap();
        assert!((value - expected).abs() < expected * 0.01, "{model:?}");
        assert!(model.change.is_some());
    }

    // Half of them took 5 seconds at most. The slowest ones are above the last bound that is known.
    // Half of the merges took 10 minutes at most, for the fleet and for one Project of it.
    for (reply, metric, group, expected) in [
        (&whole, Metric::OperationSeconds, "p50", 5.0),
        (&whole, Metric::OperationSeconds, "p95", 15.0),
        (&whole, Metric::MergeToProductionSeconds, "p50", 600.0),
        (&part, Metric::MergeToProductionSeconds, "p50", 600.0),
        (&part, Metric::MergeToProductionSeconds, "p95", 3300.0),
    ] {
        let mut found = reply.series.iter();
        let found = found.find(|one| (one.metric, &*one.group) == (metric, group));
        let found = found.unwrap();
        for count in [&found.current, &found.previous] {
            let value = count.value.unwrap();
            assert!((value - expected).abs() < expected * 0.01, "{found:?}");
        }
    }

    // A Project without a matched merge has none, and no time at all rather than a time of zero.
    let mut without = granted(false);
    without.reach.projects = vec![9];
    let reply = source.ask(&without).await;
    assert_eq!(reply.fault(&without), None);
    let of = |metric| reply.series.iter().filter(move |one| one.metric == metric);
    for one in of(Metric::DeliveredMerges) {
        assert_eq!(one.current, Count::new(Some(0.0), BTreeSet::new()));
    }
    let nothing = Count::new(None, BTreeSet::from([Reason::NoEvents]));
    for one in of(Metric::MergeToProductionSeconds) {
        assert_eq!((&one.current, &one.previous), (&nothing, &nothing));
        assert!(one.buckets.iter().all(|bucket| bucket.count == nothing));
        assert_eq!(one.change, None);
    }
    assert_eq!(of(Metric::MergeToProductionSeconds).count(), 2);
}

#[tokio::test]
async fn dashboard_leaves_out_what_is_not_all_the_callers() {
    outcomes(Backend::StandIn).await;
}

#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_leaves_out_the_same_with_a_real_prometheus() {
    outcomes(Backend::Prometheus).await;
}

/// The queries of a limited caller never read what others are in, so nothing of it can come back.
#[tokio::test]
async fn dashboard_never_asks_for_what_it_leaves_out() {
    let (url, asked) = stand_in(fleet()).await;
    answer(&url, &granted(false), PATIENCE).await;
    let own = std::mem::take(&mut *asked.lock().unwrap());
    let fleet_only = |asked: &String| {
        [TOKENS, UNATTRIBUTED, SECONDS]
            .iter()
            .any(|name| asked.contains(name))
    };
    assert!(!own.is_empty() && !own.iter().any(fleet_only));
    for expression in own.iter().filter(|asked| asked.contains(OPERATIONS)) {
        let node = format!("node=\"{}\"", Uuid::from_u128(9));
        let selectors = expression.matches(OPERATIONS).count();
        assert_eq!(expression.matches(&node).count(), selectors, "{expression}");
    }
    answer(&url, &granted(true), PATIENCE).await;
    assert!(asked.lock().unwrap().iter().any(fleet_only));

    // A caller with no Project has no series of one, rather than those of every Project.
    let mut none = granted(false);
    none.reach.projects.clear();
    asked.lock().unwrap().clear();
    let reply = answer(&url, &none, PATIENCE).await;
    assert_eq!((reply.fault(&none), reply.series.len()), (None, 3));
    let asked = asked.lock().unwrap();
    assert!(!asked.iter().any(|asked| asked.contains("project_id")));
}

/// One counter that has too much to say is a gap, and the others stay.
#[tokio::test]
async fn dashboard_keeps_what_it_could_read_beside_what_it_could_not() {
    let mut world = fleet();
    for kind in 0..=MAX_GRANTED_SERIES {
        let labels = format!("epoch=\"e2\",kind=\"k{kind}\",node=\"*\",status=\"failed\"");
        world.series.push((
            format!("{OPERATIONS}{{job=\"event-counters\",instance=\"hub\",{labels}}}"),
            Vec::new(),
        ));
    }
    let source = Backend::StandIn.store(world).await;
    let query = granted(true);
    let reply = source.ask(&query).await;
    assert_eq!(reply.fault(&query), None);
    for series in &reply.series {
        let expected = if series.metric == Metric::Operations {
            Count::new(None, BTreeSet::from([Reason::TooLarge]))
        } else {
            assert_eq!(series.current.coverage, Coverage::Complete, "{series:?}");
            continue;
        };
        assert_eq!(series.current, expected);
    }
}

/// Queries about Operations that never end hold up neither the other counters nor the machines' memory.
#[tokio::test]
async fn dashboard_answers_the_rest_while_a_large_counter_takes_too_long() {
    let (inner, _) = stand_in(fleet()).await;
    let client = hardened_client(PATIENCE, PATIENCE).build().unwrap();
    let slow = get(async move |uri: axum::http::Uri, Params(p): Parameters| {
        if p.get("query")
            .is_some_and(|query| query.contains(OPERATIONS))
        {
            std::future::pending::<()>().await;
        }
        let answer = client.get(format!("{inner}{uri}")).send().await.unwrap();
        answer.bytes().await.unwrap()
    });
    let url = serve(Router::new().fallback(slow)).await;
    let query = granted(true);
    let reply = answer(&url, &query, Duration::from_secs(5)).await;
    assert_eq!(reply.fault(&query), None);
    let late = Count::new(None, BTreeSet::from([Reason::TimedOut]));
    for series in &reply.series {
        match series.metric {
            Metric::Operations => assert_eq!(series.current, late),
            // These are large too, and wait for the same slots.
            Metric::OperationSeconds
            | Metric::DeliveredMerges
            | Metric::MergeToProductionSeconds => {}
            _ => assert_eq!(series.current.coverage, Coverage::Complete, "{series:?}"),
        }
    }
    let memory = &reply.machines[0].memory.current;
    assert!(!memory.reasons.contains(&Reason::TimedOut), "{memory:?}");
}

/// When only the tokens by model cannot be read, the answer says so, and keeps the tokens by type.
#[tokio::test]
async fn dashboard_tells_models_it_could_not_read_from_none() {
    let by_model = "by (provider, model)";
    for (status, reason) in [(None, "timed_out"), (Some(500), "unavailable")] {
        let (inner, _) = stand_in(fleet()).await;
        let client = hardened_client(PATIENCE, PATIENCE).build().unwrap();
        let partly = get(async move |uri: axum::http::Uri, Params(p): Parameters| {
            if p.get("query").is_some_and(|query| query.contains(by_model)) {
                let Some(status) = status else {
                    return std::future::pending().await;
                };
                return (StatusCode::from_u16(status).unwrap(), Vec::new());
            }
            let answer = client.get(format!("{inner}{uri}")).send().await.unwrap();
            (StatusCode::OK, answer.bytes().await.unwrap().to_vec())
        });
        let url = serve(Router::new().fallback(partly)).await;
        let query = granted(true);
        let reply = answer(&url, &query, Duration::from_secs(5)).await;
        assert_eq!(reply.fault(&query), None);
        let tokens = reply.series.iter();
        for series in tokens.filter(|one| one.metric == Metric::Tokens) {
            assert_eq!(series.current.coverage, Coverage::Complete, "{series:?}");
        }
        let sent = serde_json::to_value(&reply).unwrap();
        assert_eq!(sent["models"], json!({"found": [], "reasons": [reason]}));

        // Another caller asks for none, so nothing keeps its answer from being whole.
        let limited = granted(false);
        let reply = answer(&url, &limited, Duration::from_secs(5)).await;
        assert_eq!((reply.fault(&limited), reply.models), (None, None));
    }
    // A fleet that used no model has none, and that is no gap.
    let mut world = fleet();
    world
        .series
        .retain(|(series, _)| !series.starts_with(TOKENS));
    let reply = Backend::StandIn
        .store(world)
        .await
        .ask(&granted(true))
        .await;
    let sent = serde_json::to_value(&reply.models).unwrap();
    assert_eq!(sent, json!({"found": [], "reasons": []}));
}

#[test]
fn a_quantile_is_estimated_within_its_bucket() {
    let inf = f64::INFINITY;
    let of = |share, buckets: &[(f64, f64)]| quantile(share, buckets.to_vec());
    let buckets = [(inf, 10.0), (5.0, 8.0), (1.0, 4.0)];
    assert_eq!(of(0.2, &buckets), Some(0.5));
    assert_eq!(of(0.6, &buckets), Some(3.0));
    assert_eq!(of(0.95, &buckets), Some(5.0));
    assert_eq!(of(0.5, &[(1.0, 0.0), (inf, 0.0)]), None);
    assert_eq!(of(0.5, &[(1.0, 4.0)]), None);
    assert_eq!(of(0.5, &[]), None);
}
