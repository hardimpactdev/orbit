use std::collections::BTreeSet;

use orbit_proto::advisories::{SeverityBasis, Subject};
use serde_json::{Value, json};

use super::{
    fixture::{Failure, Feeds, advisory},
    *,
};

fn package(ecosystem: Ecosystem, name: &str, version: &str) -> Package {
    Package {
        ecosystem,
        name: name.to_owned(),
        version: version.to_owned(),
        unverified: false,
    }
}

fn npm(name: &str, version: &str) -> Package {
    package(Ecosystem::Npm, name, version)
}

fn ids<const N: usize>(ids: [&str; N]) -> Option<BTreeSet<String>> {
    Some(ids.map(str::to_owned).into())
}

fn found(store: &Store, packages: &[Package], now: DateTime<Utc>) -> Vec<Option<BTreeSet<String>>> {
    let query = Query {
        packages: packages.to_vec(),
    };
    let reply = store.answer(&query, now).unwrap();
    assert_eq!(reply.packages.len(), packages.len());
    reply
        .packages
        .into_iter()
        .map(|known| known.advisory_ids)
        .collect()
}

fn states(store: &Store, now: DateTime<Utc>) -> Vec<FeedState> {
    store.feeds(now).iter().map(|feed| feed.state).collect()
}

/// The matches of one npm package whose only advisory affects `affected`.
async fn judged(affected: Value, versions: &[&str]) -> Vec<Match> {
    let feeds = Feeds::start().await;
    let mut record = advisory("GHSA-1", Ecosystem::Npm, "example", &json!([]));
    record["affected"] = affected;
    feeds.publish(Ecosystem::Npm, &[record]);
    let folder = tempfile::tempdir().unwrap();
    let store = feeds.store(folder.path());
    let now = Utc::now();
    store.refresh(now).await;
    let packages = versions
        .iter()
        .map(|version| npm("example", version))
        .collect();
    store.answer(&Query { packages }, now).unwrap().packages
}

fn example(ranges: &Value, versions: &Value) -> Value {
    json!([{
        "package": {"ecosystem": "npm", "name": "example"},
        "ranges": ranges,
        "versions": versions,
    }])
}

fn semver(events: &Value) -> Value {
    json!([{"type": "SEMVER", "events": events}])
}

#[tokio::test]
async fn a_range_affects_the_versions_that_osv_says() {
    let all = |matches: Vec<Match>| {
        let hit = |known: Match| known.advisory_ids.map(|ids| !ids.is_empty());
        matches.into_iter().map(hit).collect::<Vec<_>>()
    };
    let (yes, no) = (Some(true), Some(false));
    for (ranges, versions, asked, expected) in [
        (
            semver(&json!([{"introduced": "1.0.0"}, {"fixed": "1.2.0"}])),
            json!([]),
            ["0.9.0", "1.0.0", "1.2.0-rc.1", "1.2.0"],
            [no, yes, yes, no],
        ),
        (
            semver(&json!([{"introduced": "0"}, {"last_affected": "1.2.0"}])),
            json!([]),
            ["0.0.1", "1.2.0", "1.2.1", "main"],
            [yes, yes, no, None],
        ),
        // Two lines that were each fixed, out of order.
        (
            semver(&json!([
                {"introduced": "2.0.0"}, {"fixed": "2.1.0"}, {"introduced": "1.0.0"}, {"fixed": "1.5.0"}
            ])),
            json!([]),
            ["1.4.9", "1.5.0", "2.0.5", "2.1.0"],
            [yes, no, yes, no],
        ),
        (
            semver(&json!([{"introduced": "1.0.0"}, {"limit": "2.0.0"}])),
            json!([]),
            ["1.0.0", "1.9.9", "2.0.0", "3.0.0"],
            [yes, yes, no, no],
        ),
        // A list counts beside the ranges, and alone.
        (
            semver(&json!([{"introduced": "3.0.0"}])),
            json!(["1.0.1"]),
            ["1.0.0", "1.0.1", "3.0.0", "v1.0.1"],
            [no, yes, yes, yes],
        ),
        (
            json!([]),
            json!(["1.0.1"]),
            ["1.0.0", "1.0.1", "1.0.2", "1.0.1-rc.1"],
            [no, yes, no, no],
        ),
        // A list does not rule out a range that cannot be compared. What it has is affected all the same.
        (
            semver(&json!([{"introduced": "0"}, {"fixed": "the next one"}])),
            json!(["1.0.1"]),
            ["1.0.0", "1.0.1", "1.0.2", "9.0.0"],
            [None, yes, None, None],
        ),
        // Another range of the same record may hold it, and that one can be compared.
        (
            json!([
                {"type": "SEMVER", "events": [{"introduced": "0"}, {"fixed": "the next one"}]},
                {"type": "SEMVER", "events": [{"introduced": "2.0.0"}, {"fixed": "3.0.0"}]},
            ]),
            json!(["1.0.1"]),
            ["1.0.0", "1.0.1", "2.5.0", "3.0.0"],
            [None, yes, yes, None],
        ),
        // Commits are no versions, so what a list does not have can still be in their range. So is any other kind of range.
        (
            json!([{"type": "GIT", "repo": "https://git.example/r", "events": [{"introduced": "0"}, {"fixed": "abc"}]}]),
            json!(["1.0.1"]),
            ["1.0.0", "1.0.1", "1.0.2", "9.0.0"],
            [None, yes, None, None],
        ),
        (
            json!([
                {"type": "SEMVER", "events": [{"introduced": "1.0.0"}, {"fixed": "2.0.0"}]},
                {"type": "GIT", "repo": "https://git.example/r", "events": [{"introduced": "0"}]},
            ]),
            json!([]),
            ["0.9.0", "1.0.0", "1.9.9", "2.0.0"],
            [None, yes, yes, None],
        ),
        (
            json!([{"type": "CALENDAR", "events": [{"since": "spring"}]}]),
            json!(["1.0.1"]),
            ["1.0.0", "1.0.1", "1.0.2", "9.0.0"],
            [None, yes, None, None],
        ),
        (
            json!([{"type": "GIT", "repo": "https://git.example/r"}]),
            json!(["1.0.1"]),
            ["1.0.0", "1.0.1", "1.0.2", "9.0.0"],
            [None, yes, None, None],
        ),
        // Nothing here can be compared, so nobody may call it clean.
        (
            semver(&json!([{"introduced": "0"}, {"fixed": "the next one"}])),
            json!([]),
            ["1.0.0", "2.0.0", "3.0.0", "4.0.0"],
            [None; 4],
        ),
        (
            json!([{"type": "GIT", "events": [{"introduced": "0"}]}]),
            json!([]),
            ["1.0.0", "2.0.0", "3.0.0", "4.0.0"],
            [None; 4],
        ),
    ] {
        let matches = judged(example(&ranges, &versions), &asked).await;
        assert_eq!(all(matches), expected, "{ranges} {versions} {asked:?}");
    }
}

#[tokio::test]
async fn an_update_is_the_newest_named_release_that_nothing_affects() {
    let feeds = Feeds::start().await;
    let one = |id: &str, events: &Value| advisory(id, Ecosystem::Npm, "example", events);
    feeds.publish(
        Ecosystem::Npm,
        &[
            one(
                "GHSA-1",
                &json!([{"introduced": "1.0.0"}, {"fixed": "1.2.0"}]),
            ),
            one(
                "GHSA-2",
                &json!([{"introduced": "2.0.0"}, {"fixed": "2.1.0"}]),
            ),
            // 2.1.0 is affected again, and the release that fixes that is none yet.
            one(
                "GHSA-3",
                &json!([{"introduced": "2.1.0"}, {"fixed": "3.0.0-rc.1"}]),
            ),
        ],
    );
    let folder = tempfile::tempdir().unwrap();
    let store = feeds.store(folder.path());
    let now = Utc::now();
    store.refresh(now).await;
    let packages = vec![
        npm("example", "0.9.0"),
        npm("example", "1.1.0"),
        npm("example", "1.2.0"),
        npm("example", "2.1.0"),
        npm("elsewhere", "1.0.0"),
    ];
    let reply = store.answer(&Query { packages }, now).unwrap();
    let known: Vec<_> = reply
        .packages
        .into_iter()
        .map(|known| (known.advisory_ids, known.update))
        .collect();
    let to = |version: &str| Some(version.to_owned());
    assert_eq!(
        known,
        [
            (ids([]), to("1.2.0")),
            (ids(["GHSA-1"]), to("1.2.0")),
            (ids([]), None),
            (ids(["GHSA-3"]), None),
            (ids([]), None),
        ]
    );
}

#[tokio::test]
async fn each_ecosystem_reads_its_own_feed_and_credits_its_databases() {
    let feeds = Feeds::start().await;
    let all = json!([{"introduced": "0"}]);
    let mut drupal = advisory(
        "DRUPAL-CONTRIB-1",
        Ecosystem::Composer,
        "drupal/Example",
        &all,
    );
    drupal["affected"][0]["package"]["ecosystem"] =
        json!("Packagist:https://packages.drupal.org/8");
    // A record can name packages of several ecosystems, and comes in the archive of each.
    let mut shared = advisory("GHSA-shared", Ecosystem::Composer, "shared", &all);
    let other = advisory("GHSA-shared", Ecosystem::Cargo, "shared", &all);
    shared["affected"]
        .as_array_mut()
        .unwrap()
        .push(other["affected"][0].clone());
    feeds.publish(Ecosystem::Composer, &[drupal, shared.clone()]);
    feeds.publish(
        Ecosystem::Cargo,
        &[
            shared,
            advisory("RUSTSEC-1", Ecosystem::Cargo, "shared", &all),
            advisory("RUSTSEC-2", Ecosystem::Cargo, "Two_Words", &all),
            advisory("NEW-1", Ecosystem::Cargo, "other", &all),
        ],
    );
    let folder = tempfile::tempdir().unwrap();
    let store = feeds.store(folder.path());
    let now = Utc::now();
    store.refresh(now).await;
    assert_eq!(
        found(
            &store,
            &[
                package(Ecosystem::Cargo, "shared", "1.0.0"),
                package(Ecosystem::Composer, "Drupal/example", "1.0.0-p1"),
                package(Ecosystem::Npm, "shared", "1.0.0"),
                package(Ecosystem::Composer, "shared", "v1.0"),
                package(Ecosystem::Cargo, "two-words", "1.0.0"),
            ],
            now
        ),
        [
            ids(["GHSA-shared", "RUSTSEC-1"]),
            ids(["DRUPAL-CONTRIB-1"]),
            ids([]),
            ids(["GHSA-shared"]),
            ids(["RUSTSEC-2"]),
        ]
    );
    let feed = store.feeds(now).pop().unwrap();
    assert_eq!(feed.ecosystem, Ecosystem::Cargo);
    assert_eq!(feed.state, FeedState::Current);
    assert_eq!(feed.source, format!("{}/crates.io/all.zip", feeds.origin));
    assert_eq!(feed.revision.map(|revision| revision.len()), Some(64));
    assert_eq!(
        feed.published_at.unwrap().to_rfc3339(),
        "2027-01-01T00:49:36+00:00"
    );
    assert_eq!(feed.checked_at, Some(now));
    let credits: Vec<_> = feed
        .databases
        .iter()
        .map(|database| (database.name.as_str(), database.licence.as_deref()))
        .collect();
    assert_eq!(
        credits,
        [
            ("GitHub Advisory Database", Some("CC-BY-4.0")),
            ("NEW", None),
            ("RustSec Advisory Database", Some("CC0-1.0")),
        ]
    );
}

#[tokio::test]
async fn a_check_sends_the_same_whatever_is_asked_and_keeps_no_question() {
    let feeds = Feeds::start().await;
    let mut sent = Vec::new();
    for packages in [
        vec![],
        vec![
            npm("@customer-acme/secret-billing", "7.7.7"),
            package(Ecosystem::Composer, "customer/private-plugin", "3.2.1"),
            package(Ecosystem::Cargo, "internal_ledger", "9.8.7"),
        ],
    ] {
        let folder = tempfile::tempdir().unwrap();
        let store = feeds.store(folder.path());
        let start = Utc::now();
        // Missing, current, due again, refused, and due again after that.
        for (hours, failure) in [
            (0, None),
            (1, None),
            (25, None),
            (50, Some(Failure::Refused)),
            (52, Some(Failure::Interrupted)),
            (54, None),
        ] {
            let now = start + TimeDelta::hours(hours);
            feeds.fail(failure);
            let query = Query {
                packages: packages.clone(),
            };
            store.answer(&query, now).unwrap();
            store.refresh(now).await;
            store.answer(&query, now).unwrap();
        }
        sent.push(feeds.requests());
        for file in std::fs::read_dir(folder.path().join("advisories")).unwrap() {
            let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
            for package in &packages {
                assert!(!text.contains(&package.name), "{}", package.name);
                assert!(!text.contains(&package.version), "{}", package.version);
            }
        }
    }
    // Each of the six catalogs at 0, 25, 50, 52 and 54 hours, and what is exploited also at 1.
    assert_eq!(sent[0].len(), 31);
    assert_eq!(sent[0], sent[1]);
    for request in &sent[0] {
        assert_eq!(request.method, "GET");
        assert!(request.body.is_empty());
        let paths = Catalog::ALL.map(fixture::path);
        assert!(paths.contains(&request.uri.as_str()), "{}", request.uri);
        for (name, _) in &request.headers {
            let expected = ["accept", "host", "if-none-match", "user-agent"];
            assert!(expected.contains(&name.as_str()), "{name}");
        }
    }
}

#[tokio::test]
async fn a_good_copy_is_checked_again_after_six_hours() {
    let feeds = Feeds::start().await;
    let folder = tempfile::tempdir().unwrap();
    let store = feeds.store(folder.path());
    let events = json!([{"introduced": "0"}]);
    for ecosystem in Ecosystem::ALL {
        feeds.publish(
            ecosystem,
            &[advisory("GHSA-1", ecosystem, "example", &events)],
        );
    }
    let mut now = Utc::now();
    store.refresh(now).await;
    for _ in 0..2 {
        assert_eq!(states(&store, now), [FeedState::Current; 3]);
        feeds.requests();
        // Only what is exploited has a shorter clock of its own.
        let signal = fixture::path(Catalog::KnownExploited);
        let asked = || {
            let asked = feeds.requests().into_iter();
            asked.map(|request| request.uri).collect::<Vec<_>>()
        };
        for hour in 1..6 {
            let at = now + TimeDelta::hours(hour);
            assert!(!store.due(at - TimeDelta::minutes(1)), "{hour}");
            store.refresh(at).await;
            assert_eq!(asked(), [signal]);
        }
        now += TimeDelta::hours(6);
        assert!(!store.due(now - TimeDelta::minutes(1)));
        store.refresh(now).await;
        assert_eq!(asked(), Catalog::ALL.map(fixture::path));
    }
}

#[tokio::test]
async fn a_withdrawn_advisory_goes_with_the_next_copy() {
    let feeds = Feeds::start().await;
    let events = json!([{"introduced": "0"}]);
    let mut first = advisory("GHSA-1", Ecosystem::Npm, "example", &events);
    let second = advisory("GHSA-2", Ecosystem::Npm, "example", &events);
    feeds.publish(Ecosystem::Npm, &[first.clone(), second.clone()]);
    let folder = tempfile::tempdir().unwrap();
    let store = feeds.store(folder.path());
    let now = Utc::now();
    store.refresh(now).await;
    let packages = [npm("example", "1.0.0")];
    assert_eq!(found(&store, &packages, now), [ids(["GHSA-1", "GHSA-2"])]);
    let before = store.feeds(now)[1].revision.clone();

    first["withdrawn"] = json!("2026-12-31T00:00:00Z");
    feeds.publish(Ecosystem::Npm, &[first, second]);
    let now = now + TimeDelta::hours(25);
    store.refresh(now).await;
    assert_eq!(found(&store, &packages, now), [ids(["GHSA-2"])]);
    assert_ne!(store.feeds(now)[1].revision, before);
}

#[tokio::test]
async fn a_failed_check_keeps_the_last_good_copy_as_stale() {
    let feeds = Feeds::start().await;
    let events = json!([{"introduced": "0"}]);
    feeds.publish(
        Ecosystem::Npm,
        &[advisory("GHSA-1", Ecosystem::Npm, "example", &events)],
    );
    let folder = tempfile::tempdir().unwrap();
    let store = feeds.store(folder.path());
    let mut now = Utc::now();
    let packages = [npm("example", "1.0.0"), npm("clean", "1.0.0")];
    // Without a copy everything is unknown.
    assert_eq!(states(&store, now), [FeedState::Missing; 3]);
    assert_eq!(found(&store, &packages, now), [None, None]);
    store.refresh(now).await;
    assert_eq!(states(&store, now), [FeedState::Current; 3]);
    assert_eq!(found(&store, &packages, now), [ids(["GHSA-1"]), ids([])]);
    let good = store.feeds(now)[1].clone();

    feeds.publish(
        Ecosystem::Npm,
        &[advisory("GHSA-2", Ecosystem::Npm, "clean", &events)],
    );
    for failure in [Failure::Refused, Failure::Interrupted, Failure::Garbled] {
        feeds.fail(Some(failure));
        now += TimeDelta::hours(25);
        store.refresh(now).await;
        // Also for an agent that starts again.
        let store = feeds.store(folder.path());
        assert_eq!(states(&store, now), [FeedState::Stale; 3], "{failure:?}");
        // What it names still holds. What it does not name is not clean.
        assert_eq!(found(&store, &packages, now), [ids(["GHSA-1"]), None]);
        let stale = store.feeds(now)[1].clone();
        assert_eq!(stale.revision, good.revision);
        assert_eq!(stale.checked_at, good.checked_at);
        assert!(!store.due(now + TimeDelta::minutes(59)));
        assert!(store.due(now + TimeDelta::minutes(60)));
    }

    feeds.fail(None);
    now += TimeDelta::hours(1);
    store.refresh(now).await;
    assert_eq!(states(&store, now), [FeedState::Current; 3]);
    assert_eq!(found(&store, &packages, now), [ids([]), ids(["GHSA-2"])]);
    // Nobody looked for two days, as when Metrics was off.
    now += TimeDelta::hours(48);
    assert_eq!(states(&store, now), [FeedState::Stale; 3]);
    assert_eq!(found(&store, &packages, now), [None, ids(["GHSA-2"])]);
}

#[tokio::test]
async fn an_archive_with_an_unreadable_record_is_no_copy() {
    let feeds = Feeds::start().await;
    let events = json!([{"introduced": "0"}]);
    let good = advisory("GHSA-1", Ecosystem::Npm, "example", &events);
    let odd = advisory(
        "GHSA-2",
        Ecosystem::Npm,
        "example",
        &json!([{"unheard_of": "1.0.0"}]),
    );
    feeds.publish(Ecosystem::Npm, &[good, odd]);
    let folder = tempfile::tempdir().unwrap();
    let store = feeds.store(folder.path());
    let now = Utc::now();
    store.refresh(now).await;
    let expected = [FeedState::Current, FeedState::Missing, FeedState::Current];
    assert_eq!(states(&store, now), expected);
    assert_eq!(found(&store, &[npm("example", "1.0.0")], now), [None]);
}

/// Nothing is in a range without a beginning, so a record that lost it would call every version clean.
#[tokio::test]
async fn a_record_without_the_events_of_an_ordered_range_keeps_the_last_good_copy() {
    let fixed = json!([{"introduced": "0"}, {"fixed": "1.2.0"}]);
    let good = advisory("GHSA-1", Ecosystem::Npm, "example", &fixed);
    for range in [
        json!({"type": "SEMVER"}),
        json!({"type": "ECOSYSTEM"}),
        json!({"type": "SEMVER", "events": null}),
        json!({"type": "SEMVER", "events": []}),
        json!({"type": "SEMVER", "events": [{"fixed": "2.0.0"}]}),
    ] {
        let feeds = Feeds::start().await;
        feeds.publish(Ecosystem::Npm, std::slice::from_ref(&good));
        let folder = tempfile::tempdir().unwrap();
        let store = feeds.store(folder.path());
        let now = Utc::now();
        store.refresh(now).await;
        let before = store.feeds(now)[1].clone();
        let packages = ["1.0.0", "1.5.0"].map(|version| npm("example", version));
        assert_eq!(found(&store, &packages, now), [ids(["GHSA-1"]), ids([])]);

        let mut odd = advisory("GHSA-2", Ecosystem::Npm, "example", &json!([]));
        odd["affected"] = example(&json!([range]), &json!(["1.0.0"]));
        feeds.publish(Ecosystem::Npm, &[good.clone(), odd]);
        let later = now + TimeDelta::hours(25);
        store.refresh(later).await;
        let after = store.feeds(later)[1].clone();
        assert_eq!(after.state, FeedState::Stale, "{range}");
        assert_eq!(after.revision, before.revision);
        assert_eq!(found(&store, &packages, later), [ids(["GHSA-1"]), None]);
    }
}

#[tokio::test]
async fn a_fix_that_an_unreadable_range_may_affect_is_no_update() {
    let feeds = Feeds::start().await;
    let fixed = json!([{"introduced": "0"}, {"fixed": "2.0.0"}]);
    let first = advisory("GHSA-1", Ecosystem::Composer, "vendor/package", &fixed);
    let mut mixed = advisory(
        "GHSA-2",
        Ecosystem::Composer,
        "vendor/package",
        &json!([{"introduced": "1.0.0-dev"}, {"fixed": "3.0.0"}]),
    );
    mixed["affected"][0]["versions"] = json!(["1.0.0"]);
    feeds.publish(Ecosystem::Composer, &[first, mixed]);
    let folder = tempfile::tempdir().unwrap();
    let store = feeds.store(folder.path());
    let now = Utc::now();
    store.refresh(now).await;
    let packages = ["1.0.0", "1.5.0", "2.5.0"]
        .map(|version| package(Ecosystem::Composer, "vendor/package", version))
        .to_vec();
    let known: Vec<_> = store
        .answer(&Query { packages }, now)
        .unwrap()
        .packages
        .into_iter()
        .map(|known| (known.advisory_ids, known.update))
        .collect();
    assert_eq!(
        known,
        [
            (ids(["GHSA-1", "GHSA-2"]), None),
            (ids(["GHSA-1"]), None),
            (None, None),
        ]
    );
}

#[tokio::test]
async fn a_fix_that_a_range_of_commits_may_affect_is_no_update() {
    let fixed = json!([{"type": "SEMVER", "events": [{"introduced": "0"}, {"fixed": "2.0.0"}]}]);
    let mut affected = example(&fixed, &json!([]));
    let known = judged(affected.clone(), &["1.0.0"]).await;
    assert_eq!(known[0].update.as_deref(), Some("2.0.0"));
    let commits = example(
        &json!([{"type": "GIT", "events": [{"introduced": "0"}]}]),
        &json!(["1.0.0"]),
    );
    affected.as_array_mut().unwrap().push(commits[0].clone());
    let known = judged(affected, &["1.0.0", "1.5.0", "2.0.0"]).await;
    let known: Vec<_> = known
        .into_iter()
        .map(|known| (known.advisory_ids, known.update))
        .collect();
    assert_eq!(
        known,
        [
            (ids(["GHSA-1"]), None),
            (ids(["GHSA-1"]), None),
            (None, None)
        ]
    );
}

#[tokio::test]
async fn a_check_that_the_agent_did_not_finish_leaves_the_copy_stale() {
    let feeds = Feeds::start().await;
    let events = json!([{"introduced": "0"}]);
    feeds.publish(
        Ecosystem::Npm,
        &[advisory("GHSA-1", Ecosystem::Npm, "example", &events)],
    );
    let folder = tempfile::tempdir().unwrap();
    let start = Utc::now();
    feeds.store(folder.path()).refresh(start).await;
    let packages = [npm("example", "1.0.0"), npm("clean", "1.0.0")];

    // The agent stops in the middle of an archive, at the first feed and at the last.
    for (order, ecosystem) in Ecosystem::ALL.into_iter().enumerate() {
        let now = start + TimeDelta::hours(25);
        let folder = copied(folder.path());
        let store = feeds.store(folder.path());
        feeds.requests();
        feeds.fail_only(ecosystem, Failure::Stalled);
        let refresh = store.refresh(now);
        let stalled = async {
            while feeds.requests_so_far() <= order {
                tokio::task::yield_now().await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            // The agent that is at it goes on with what it confirmed yesterday.
            assert_eq!(states(&store, now), [FeedState::Current; 3]);
        };
        tokio::select! {
            () = refresh => panic!("the archive never ends"),
            () = stalled => {}
        }
        drop(store);
        feeds.fail(None);

        let store = feeds.store(folder.path());
        let place = Ecosystem::ALL
            .iter()
            .position(|of| *of == ecosystem)
            .unwrap();
        for now in [now, now + TimeDelta::hours(1)] {
            assert_eq!(
                states(&store, now)[place],
                FeedState::Stale,
                "{ecosystem:?}"
            );
        }
        if ecosystem == Ecosystem::Npm {
            assert_eq!(found(&store, &packages, now), [ids(["GHSA-1"]), None]);
        }
        assert!(store.due(now), "it is tried again at once");
        store.refresh(now).await;
        assert_eq!(states(&store, now), [FeedState::Current; 3]);
        assert_eq!(found(&store, &packages, now), [ids(["GHSA-1"]), ids([])]);
    }
}

fn copied(from: &std::path::Path) -> tempfile::TempDir {
    let to = tempfile::tempdir().unwrap();
    std::fs::create_dir(to.path().join("advisories")).unwrap();
    for file in std::fs::read_dir(from.join("advisories")).unwrap() {
        let file = file.unwrap();
        std::fs::copy(
            file.path(),
            to.path().join("advisories").join(file.file_name()),
        )
        .unwrap();
    }
    to
}

#[tokio::test]
async fn a_copy_belongs_to_the_address_it_came_from() {
    let (first, second) = (Feeds::start().await, Feeds::start().await);
    let events = json!([{"introduced": "0"}]);
    first.publish(
        Ecosystem::Npm,
        &[advisory("GHSA-1", Ecosystem::Npm, "example", &events)],
    );
    second.publish(
        Ecosystem::Npm,
        &[advisory("GHSA-2", Ecosystem::Npm, "example", &events)],
    );
    let folder = tempfile::tempdir().unwrap();
    let now = Utc::now();
    first.store(folder.path()).refresh(now).await;
    let packages = [npm("example", "1.0.0"), npm("clean", "1.0.0")];

    let store = second.store(folder.path());
    for feed in store.feeds(now) {
        assert!(feed.source.starts_with(&second.origin));
        assert_eq!(feed.state, FeedState::Missing);
        assert_eq!((feed.revision, feed.checked_at), (None, None));
        assert!(feed.databases.is_empty());
    }
    assert_eq!(found(&store, &packages, now), [None, None]);
    assert!(store.due(now), "the new address is asked at once");
    // Nor does a failure there bring the other copy back.
    second.fail(Some(Failure::Refused));
    store.refresh(now).await;
    assert_eq!(states(&store, now), [FeedState::Missing; 3]);

    second.fail(None);
    let later = now + TimeDelta::hours(1);
    store.refresh(later).await;
    for request in second.requests() {
        let conditional = request
            .headers
            .iter()
            .any(|(name, _)| name == "if-none-match");
        assert!(!conditional, "{request:?}");
    }
    assert_eq!(states(&store, later), [FeedState::Current; 3]);
    assert_eq!(found(&store, &packages, later), [ids(["GHSA-2"]), ids([])]);

    // Back at the first address, which did not see this copy either.
    let store = first.store(folder.path());
    assert_eq!(states(&store, later), [FeedState::Missing; 3]);
}

fn subject(catalog: Catalog, release: Option<&str>, name: &str, version: &str) -> Subject {
    Subject {
        catalog,
        release: release.map(str::to_owned),
        name: name.to_owned(),
        version: version.to_owned(),
        ids: BTreeSet::new(),
    }
}

/// Everything that `store` rules on `subjects`, in as many answers as it takes.
fn rulings(store: &Store, subjects: &[Subject], now: DateTime<Utc>) -> (Vec<bool>, Vec<Ruling>) {
    let mut all = Vec::new();
    loop {
        let call = Assess {
            subjects: subjects.to_vec(),
            skip: all.len(),
        };
        let answer = store.assess(&call, now).unwrap();
        assert!(serde_json::to_vec(&answer).unwrap().len() < 900 * 1024);
        all.extend(answer.rulings);
        if !answer.more {
            return (answer.comparable, all);
        }
    }
}

fn verdicts(rulings: &[Ruling]) -> Vec<(usize, &str, Verdict, Option<&str>)> {
    rulings
        .iter()
        .map(|ruling| {
            let fixed = ruling.fixed_version.as_deref();
            (ruling.subject, ruling.id.as_str(), ruling.verdict, fixed)
        })
        .collect()
}

#[tokio::test]
async fn a_distribution_rules_on_each_release_with_the_fixes_that_it_ported_back() {
    let feeds = Feeds::start().await;
    let until = |fixed: &str| json!([{"introduced": "0"}, {"fixed": fixed}]);
    // Upstream fixed it in 9.8. Each release has the fix in its own older version.
    let mut ssh = advisory(
        "DEBIAN-CVE-1",
        Catalog::Debian,
        "openssh",
        &until("1:9.2p1-2+deb12u3"),
    );
    let mut next = ssh["affected"][0].clone();
    next["package"]["ecosystem"] = json!("Debian:13");
    next["ranges"][0]["events"] = until("1:9.7p1-7");
    ssh["affected"].as_array_mut().unwrap().push(next);
    ssh["affected"][0]["ecosystem_specific"] = json!({"urgency": "high"});
    ssh["affected"][1]["ecosystem_specific"] = json!({"urgency": "not yet assigned"});
    ssh["upstream"] = json!(["CVE-1"]);
    ssh["severity"] = json!([{"type": "CVSS_V3", "score": "CVSS:3.1/synthetic"}]);
    feeds.publish(Catalog::Debian, &[ssh]);
    let mut noble = advisory(
        "UBUNTU-CVE-1",
        Catalog::Ubuntu,
        "openssh",
        &until("1:9.6p1-3ubuntu13.3"),
    );
    noble["severity"] = json!([
        {"type": "CVSS_V3", "score": "CVSS:3.1/synthetic"}, {"type": "Ubuntu", "score": "medium"},
    ]);
    // Only subscribers get this fix, and a kernel of its own is no package of the release.
    let mut paid = advisory(
        "UBUNTU-CVE-2",
        Catalog::Ubuntu,
        "ffmpeg",
        &until("7:6.1-1ubuntu1+esm1"),
    );
    paid["affected"][0]["package"]["ecosystem"] = json!("Ubuntu:Pro:24.04:LTS");
    let mut kernel = advisory("UBUNTU-CVE-3", Catalog::Ubuntu, "openssh", &until("9:9"));
    kernel["affected"][0]["package"]["ecosystem"] = json!("Ubuntu:Pro:FIPS-updates:24.04:LTS");
    feeds.publish(Catalog::Ubuntu, &[noble, paid, kernel]);
    feeds.publish(
        Catalog::KnownExploited,
        &[fixture::exploited("CVE-1", "2026-12-30")],
    );
    let folder = tempfile::tempdir().unwrap();
    let store = feeds.store(folder.path());
    let now = Utc::now();
    store.refresh(now).await;

    let (debian, ubuntu) = (Catalog::Debian, Catalog::Ubuntu);
    let asked = [
        subject(debian, Some("12"), "openssh", "1:9.2p1-2+deb12u2"),
        subject(debian, Some("12"), "openssh", "1:9.2p1-2+deb12u3"),
        subject(debian, Some("13"), "openssh", "1:9.2p1-2+deb12u3"),
        subject(debian, Some("11"), "openssh", "1:8.4p1-5"),
        subject(debian, None, "openssh", "1:8.4p1-5"),
        subject(ubuntu, Some("24.04"), "openssh", "1:9.6p1-3ubuntu13.3"),
        subject(ubuntu, Some("24.04"), "openssh", "1:9.6p1-3ubuntu13"),
        Subject {
            ids: BTreeSet::from(["UBUNTU-CVE-2".to_owned()]),
            ..subject(ubuntu, Some("24.04"), "ffmpeg", "7:6.1-1ubuntu1")
        },
    ];
    let (comparable, found) = rulings(&store, &asked, now);
    assert_eq!(
        comparable,
        [true, true, true, false, false, true, true, true]
    );
    assert_eq!(
        verdicts(&found),
        [
            (
                0,
                "DEBIAN-CVE-1",
                Verdict::Affected,
                Some("1:9.2p1-2+deb12u3")
            ),
            (2, "DEBIAN-CVE-1", Verdict::Affected, Some("1:9.7p1-7")),
            (
                6,
                "UBUNTU-CVE-1",
                Verdict::Affected,
                Some("1:9.6p1-3ubuntu13.3")
            ),
            (7, "UBUNTU-CVE-2", Verdict::Unknown, None),
        ]
    );
    let records: Vec<_> = found
        .iter()
        .map(|one| one.record.as_ref().unwrap())
        .collect();
    let severity = |index: usize| {
        let severity = records[index].severity.as_ref().unwrap();
        (
            severity.basis,
            severity.kind.as_str(),
            severity.score.as_str(),
        )
    };
    // The vendor's word for the release counts first, then that for all of them, and then the vector.
    assert_eq!(severity(0), (SeverityBasis::Release, "Debian", "high"));
    assert_eq!(
        severity(1),
        (SeverityBasis::Cvss, "CVSS_V3", "CVSS:3.1/synthetic")
    );
    assert_eq!(severity(2), (SeverityBasis::Vendor, "Ubuntu", "medium"));
    // What it is about is no alias, and tells all the same that it is exploited. Nothing is said of the others.
    assert!(records[0].aliases.is_empty());
    let exploited = records[0].known_exploited.as_ref().unwrap();
    assert_eq!(
        (
            exploited.cve.as_str(),
            exploited.added_on.to_string().as_str()
        ),
        ("CVE-1", "2026-12-30")
    );
    assert_eq!(records[2].known_exploited, None);
    assert_eq!(records[2].database.licence.as_deref(), Some("CC-BY-SA-4.0"));
}

#[tokio::test]
async fn an_assessment_rules_on_what_it_is_asked_for_in_as_many_answers_as_it_takes() {
    let feeds = Feeds::start().await;
    let fixed = |id: &str, version: &str| {
        let events = json!([{"introduced": "1.0.0"}, {"fixed": version}]);
        advisory(id, Ecosystem::Npm, "example", &events)
    };
    let mut two = fixed("GHSA-two", "1.5.0");
    // The same advisory has the other branch in an entry of its own.
    let branch = fixed("GHSA-two", "2.3.0")["affected"][0].clone();
    two["affected"].as_array_mut().unwrap().push(branch);
    two["affected"][1]["ranges"][0]["events"] =
        json!([{"introduced": "2.0.0"}, {"fixed": "2.3.0"}]);
    two["aliases"] = json!(["CVE-two"]);
    two["database_specific"] = json!({"severity": "HIGH"});
    let mut withdrawn = fixed("GHSA-withdrawn", "9.0.0");
    withdrawn["withdrawn"] = json!("2026-12-31T00:00:00Z");
    let many = (0..3000).map(|index| fixed(&format!("GHSA-many-{index:04}"), "1.1.0"));
    let all: Vec<_> = [two, withdrawn].into_iter().chain(many).collect();
    feeds.publish(Ecosystem::Npm, &all);
    let folder = tempfile::tempdir().unwrap();
    let store = feeds.store(folder.path());
    let now = Utc::now();
    store.refresh(now).await;

    let ids = ["GHSA-two", "GHSA-withdrawn", "GHSA-many-0007", "GHSA-gone"];
    let ids: BTreeSet<_> = ids.map(str::to_owned).into();
    let asked = ["1.2.0", "2.1.0", "1.0.5", "dev-main"].map(|version| Subject {
        ids: ids.clone(),
        ..subject(Catalog::Npm, None, "example", version)
    });
    let (comparable, found) = rulings(&store, &asked, now);
    assert_eq!(comparable, [true, true, true, false]);
    let of = |subject: usize| {
        let all = verdicts(&found).into_iter();
        all.filter(|(of, ..)| *of == subject)
            .map(|(_, id, verdict, fixed)| (id, verdict, fixed))
            .collect::<Vec<_>>()
    };
    let others = [
        ("GHSA-gone", Verdict::Unlisted, None),
        ("GHSA-many-0007", Verdict::NotAffected, None),
    ];
    let withdrawn = ("GHSA-withdrawn", Verdict::Withdrawn, None);
    for (subject, fixed) in [(0, "1.5.0"), (1, "2.3.0")] {
        let two = ("GHSA-two", Verdict::Affected, Some(fixed));
        assert_eq!(of(subject), [others[0], others[1], two, withdrawn]);
    }
    assert_eq!(of(2).len(), 3003);
    // Nothing can be compared with a branch. That an advisory is withdrawn holds for it all the same.
    let unknown = |id| (id, Verdict::Unknown, None);
    assert_eq!(
        of(3),
        [
            unknown("GHSA-gone"),
            unknown("GHSA-many-0007"),
            unknown("GHSA-two"),
            withdrawn
        ]
    );
    let record = found[2].record.as_ref().unwrap();
    assert_eq!(record.aliases, BTreeSet::from(["CVE-two".to_owned()]));
    assert_eq!(record.fixed_versions, ["1.5.0", "2.3.0"]);
    assert_eq!(record.affected_ranges.len(), 2);
    let severity = record.severity.as_ref().unwrap();
    assert_eq!(
        (severity.basis, severity.score.as_str()),
        (SeverityBasis::Database, "high")
    );
    assert!(found[3].record.as_ref().unwrap().withdrawn_at.is_some());
}

/// What a record says of a package is told as it is published: where a range ends without a fix, and the versions that it names beside
/// its ranges.
#[tokio::test]
async fn an_assessment_tells_limits_and_listed_versions_as_they_are_published() {
    let feeds = Feeds::start().await;
    let folder = tempfile::tempdir().unwrap();
    let store = feeds.store(folder.path());
    let mut now = Utc::now();
    let mut told = async |catalog: Catalog, affected: Value, version: &str| {
        let mut record = advisory("GHSA-1", catalog, "example", &json!([]));
        for key in ["ranges", "versions"] {
            record["affected"][0][key] = affected[0][key].clone();
        }
        feeds.publish(catalog, &[record]);
        now += TimeDelta::hours(7);
        store.refresh(now).await;
        let release = (catalog == Catalog::Debian).then_some("12");
        let (_, found) = rulings(
            &store,
            &[subject(catalog, release, "example", version)],
            now,
        );
        assert_eq!(verdicts(&found), [(0, "GHSA-1", Verdict::Affected, None)]);
        let record = serde_json::to_value(found[0].record.as_ref().unwrap()).unwrap();
        assert_eq!(record["fixed_versions"], json!([]));
        (
            record["affected_ranges"].clone(),
            record["affected_versions"].clone(),
        )
    };
    let range = |introduced: &str, limits: Value| json!([{"introduced": introduced, "fixed": null, "last_affected": null, "limits": limits}]);
    // It ends before 2.0.0, and nobody says that this has a fix.
    let limited = example(
        &semver(&json!([{"introduced": "1.0.0"}, {"limit": "2.0.0"}])),
        &json!([]),
    );
    assert_eq!(
        told(Catalog::Npm, limited, "1.9.9").await,
        (range("1.0.0", json!(["2.0.0"])), json!([]))
    );
    let wider = example(
        &semver(&json!([{"introduced": "1.0.0"}, {"limit": "2.0.0"}, {"limit": "*"}])),
        &json!([]),
    );
    assert_eq!(
        told(Catalog::Npm, wider, "1.9.9").await,
        (range("1.0.0", json!(["2.0.0", "*"])), json!([]))
    );
    // The version is affected because the list names it. What the range has too is not said twice.
    let mixed = || {
        example(
            &semver(&json!([{"introduced": "3.0.0"}])),
            &json!(["1.0.1", "3.0.0", "3.1.0"]),
        )
    };
    for catalog in [Catalog::Npm, Catalog::Debian] {
        assert_eq!(
            told(catalog, mixed(), "1.0.1").await,
            (range("3.0.0", json!([])), json!(["1.0.1"]))
        );
    }
    // Every one counts where there is no range, however many there are.
    let many: Vec<_> = (0..200).map(|patch| format!("1.0.{patch}")).collect();
    let listed = example(&json!([]), &json!(many));
    assert_eq!(
        told(Catalog::Npm, listed, "1.0.199").await,
        (json!([]), json!(many))
    );
}

/// A publisher can take back an advisory and what it named with it. It says so all the same, which an ID that is simply gone does not.
#[tokio::test]
async fn a_withdrawal_that_names_no_package_is_no_missing_record() {
    let feeds = Feeds::start().await;
    let folder = tempfile::tempdir().unwrap();
    let store = feeds.store(folder.path());
    let events = json!([{"introduced": "0"}]);
    let mut now = Utc::now();
    for (catalog, release) in [(Catalog::Npm, None), (Catalog::Ubuntu, Some("24.04"))] {
        let one = |id: &str| advisory(id, catalog, "example", &events);
        let asked = Subject {
            ids: ["GHSA-1", "GHSA-2", "GHSA-3"].map(str::to_owned).into(),
            ..subject(catalog, release, "example", "1.0.0")
        };
        let mut retracted = one("GHSA-1");
        retracted.as_object_mut().unwrap().remove("affected");
        retracted["withdrawn"] = json!("2026-12-31T00:00:00Z");
        retracted["aliases"] = json!(["CVE-1"]);
        // One names another package by now.
        let mut elsewhere = advisory("GHSA-2", catalog, "other", &events);
        elsewhere["withdrawn"] = json!("2026-12-30T00:00:00Z");
        feeds.publish(catalog, &[retracted, elsewhere, one("GHSA-4")]);
        now += TimeDelta::hours(7);
        store.refresh(now).await;
        // Also of a version that nobody can compare.
        let odd = Subject {
            version: "main".into(),
            ..asked.clone()
        };
        let (_, found) = rulings(&store, &[asked, odd], now);
        assert_eq!(
            verdicts(&found),
            [
                (0, "GHSA-1", Verdict::Withdrawn, None),
                (0, "GHSA-2", Verdict::Withdrawn, None),
                (0, "GHSA-3", Verdict::Unlisted, None),
                (0, "GHSA-4", Verdict::Affected, None),
                (1, "GHSA-1", Verdict::Withdrawn, None),
                (1, "GHSA-2", Verdict::Withdrawn, None),
                (1, "GHSA-3", Verdict::Unknown, None),
            ]
        );
        let record = found[0].record.as_ref().unwrap();
        assert_eq!(
            record.withdrawn_at.unwrap().to_rfc3339(),
            "2026-12-31T00:00:00+00:00"
        );
        assert_eq!(record.aliases, BTreeSet::from(["CVE-1".to_owned()]));
        assert!(found[2].record.is_none());
    }
}

/// The published feeds of today: every record can be read, and nearly all can be compared. Needs each archive at its place in a
/// mirror ([`fixture::path`]) under the folder, and fails without one.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_ADVISORY_FEEDS"]
async fn the_published_feeds_can_be_imported_and_compared() {
    let source = std::env::var("ORBIT_TEST_ADVISORY_FEEDS").unwrap();
    import_and_compare(std::path::Path::new(&source));
}

/// That proof cannot pass without having compared something of each feed.
#[tokio::test]
async fn the_proof_of_the_published_feeds_needs_every_archive() {
    let feeds = Feeds::start().await;
    let fixed = |version: &str| json!([{"introduced": "0"}, {"fixed": version}]);
    for (catalog, name, version) in [
        (Catalog::Composer, "guzzlehttp/guzzle", "7.4.5"),
        (Catalog::Npm, "lodash", "4.17.21"),
        (Catalog::Cargo, "time", "0.2.23"),
        (Catalog::Debian, "openssh", "1:9.2p1-2+deb12u3"),
        (Catalog::Ubuntu, "openssh", "1:9.6p1-3ubuntu13.3"),
    ] {
        feeds.publish(
            catalog,
            &[advisory("GHSA-1", catalog, name, &fixed(version))],
        );
    }
    let exploited =
        (0..1001).map(|index| fixture::exploited(&format!("CVE-{index}"), "2026-12-30"));
    feeds.publish(Catalog::KnownExploited, &exploited.collect::<Vec<_>>());
    let passes =
        |folder: &std::path::Path| std::panic::catch_unwind(|| import_and_compare(folder)).is_ok();
    let folder = tempfile::tempdir().unwrap();
    assert!(!passes(folder.path()), "nothing is there");
    feeds.save(folder.path());
    assert!(passes(folder.path()));
    for catalog in Catalog::ALL {
        let archive = folder.path().join(&fixture::path(catalog)[1..]);
        std::fs::write(&archive, "no archive").unwrap();
        assert!(!passes(folder.path()), "{catalog:?} cannot be read");
        std::fs::remove_file(&archive).unwrap();
        assert!(!passes(folder.path()), "{catalog:?} is missing");
        feeds.save(folder.path());
    }
    // One that can be read and lacks what is compared does not pass either.
    feeds.publish(Catalog::Npm, &[]);
    feeds.save(folder.path());
    assert!(!passes(folder.path()));
}

fn import_and_compare(source: &std::path::Path) {
    let folder = tempfile::tempdir().unwrap();
    let store = Store::at(folder.path().to_owned(), "http://127.0.0.1:9");
    let now = Utc::now();
    let origin = |catalog| catalog::Origin {
        source: store.source(catalog),
        etag: None,
        revision: String::new(),
        published_at: None,
    };
    for catalog in Catalog::ALL {
        let archive = source.join(&fixture::path(catalog)[1..]);
        let archive = File::open(&archive)
            .unwrap_or_else(|error| panic!("{catalog:?} at {}: {error}", archive.display()));
        let started = std::time::Instant::now();
        let lines = catalog::import(catalog, archive, origin(catalog)).unwrap();
        std::fs::write(store.path(catalog), &lines).unwrap();
        println!(
            "{catalog:?}: {} bytes in {:?}",
            lines.len(),
            started.elapsed()
        );
        let (affected, clean) = match catalog {
            Catalog::Composer => (
                ("guzzlehttp/guzzle", "7.4.0"),
                ("orbit-fixture/none", "1.0.0"),
            ),
            Catalog::Npm => (("lodash", "4.17.20"), ("@orbit-fixture/none", "1.0.0")),
            Catalog::Cargo => (("time", "0.1.43"), ("orbit-fixture-none", "1.0.0")),
            Catalog::Debian => (
                ("openssh", "1:9.2p1-2+deb12u2"),
                ("orbit-fixture-none", "1"),
            ),
            Catalog::Ubuntu => (
                ("openssh", "1:9.6p1-3ubuntu13"),
                ("orbit-fixture-none", "1"),
            ),
            Catalog::KnownExploited => {
                let dates = store.copy(catalog).unwrap().unwrap().dates().unwrap();
                assert!(dates.len() > 1000);
                continue;
            }
        };
        let release = match catalog {
            Catalog::Debian => Some("12"),
            Catalog::Ubuntu => Some("24.04"),
            _ => None,
        };
        let asked =
            [affected, clean].map(|(name, version)| subject(catalog, release, name, version));
        let started = std::time::Instant::now();
        let (comparable, found) = rulings(&store, &asked, now);
        println!(
            "{} rulings in {:?}: {:?}",
            found.len(),
            started.elapsed(),
            found[0]
        );
        assert_eq!(comparable, [true, true]);
        assert!(
            found
                .iter()
                .all(|ruling| ruling.subject == 0 && ruling.verdict == Verdict::Affected)
        );
        assert!(found.iter().any(|ruling| ruling.fixed_version.is_some()));
        if let Some(ecosystem) = Ecosystem::ALL
            .into_iter()
            .find(|of| Catalog::from(*of) == catalog)
        {
            let asked = [affected, clean].map(|(name, version)| package(ecosystem, name, version));
            let known = store
                .copy(catalog)
                .unwrap()
                .unwrap()
                .matches(&asked.each_ref())
                .unwrap();
            let all: BTreeSet<_> = found.into_iter().map(|ruling| ruling.id).collect();
            assert_eq!(known[0].advisory_ids, Some(all));
            assert!(known[0].update.is_some());
            assert_eq!(
                known[1],
                Match {
                    advisory_ids: ids([]),
                    update: None
                }
            );
        }
    }
}
