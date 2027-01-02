use std::collections::BTreeSet;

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
    // Each of the three feeds at 0, 25, 50, 52 and 54 hours.
    assert_eq!(sent[0].len(), 15);
    assert_eq!(sent[0], sent[1]);
    for request in &sent[0] {
        assert_eq!(request.method, "GET");
        assert!(request.body.is_empty());
        let paths = ["/Packagist/all.zip", "/npm/all.zip", "/crates.io/all.zip"];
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
        let early = now + TimeDelta::minutes(6 * 60 - 1);
        assert!(!store.due(early));
        store.refresh(early).await;
        assert!(feeds.requests().is_empty());
        now += TimeDelta::hours(6);
        assert!(store.due(now));
        store.refresh(now).await;
        assert_eq!(feeds.requests().len(), 3);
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

/// The published feeds of today: every record can be read, and nearly all can be compared. Needs the three archives as
/// `<folder>/<ecosystem>/all.zip`.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_ADVISORY_FEEDS"]
async fn the_published_feeds_can_be_imported_and_compared() {
    let source = PathBuf::from(std::env::var("ORBIT_TEST_ADVISORY_FEEDS").unwrap());
    let folder = tempfile::tempdir().unwrap();
    for (ecosystem, packages) in [
        (
            Ecosystem::Composer,
            [
                ("guzzlehttp/guzzle", "7.4.0"),
                ("orbit-fixture/none", "1.0.0"),
            ],
        ),
        (
            Ecosystem::Npm,
            [("lodash", "4.17.20"), ("@orbit-fixture/none", "1.0.0")],
        ),
        (
            Ecosystem::Cargo,
            [("time", "0.1.43"), ("orbit-fixture-none", "1.0.0")],
        ),
    ] {
        let archive = source.join(catalog::osv_name(ecosystem)).join("all.zip");
        let archive = File::open(archive).unwrap();
        let started = std::time::Instant::now();
        let lines = catalog::import(
            ecosystem,
            archive,
            catalog::Origin {
                source: String::new(),
                etag: None,
                revision: String::new(),
                published_at: None,
            },
        )
        .unwrap();
        let path = folder.path().join(name(ecosystem));
        std::fs::write(&path, &lines).unwrap();
        println!(
            "{ecosystem:?}: {} bytes in {:?}",
            lines.len(),
            started.elapsed()
        );
        let started = std::time::Instant::now();
        let asked = packages.map(|(name, version)| package(ecosystem, name, version));
        let (_, lines) = catalog::open(&path, "").unwrap().unwrap();
        let known = catalog::matches(ecosystem, lines, &asked.each_ref()).unwrap();
        println!("{known:?} in {:?}", started.elapsed());
        assert!(!known[0].advisory_ids.as_ref().unwrap().is_empty());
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
