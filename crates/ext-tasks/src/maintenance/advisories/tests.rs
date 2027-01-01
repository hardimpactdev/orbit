use std::{cell::RefCell, collections::BTreeSet, future::ready};

use chrono::{DateTime, TimeDelta, Utc};
use orbit_agent::advisories::{
    Store,
    fixture::{Failure, Feeds, advisory},
};
use orbit_proto::dependencies::Ecosystem;
use serde_json::json;

use super::*;

pub(in crate::maintenance) fn package(ecosystem: Ecosystem, name: &str, version: &str) -> Package {
    Package {
        ecosystem,
        name: name.to_owned(),
        version: version.to_owned(),
        unverified: false,
    }
}

/// What the Hub gets from a Metrics node with `store`.
pub(in crate::maintenance) async fn answered(
    store: &Store,
    packages: &[Package],
    now: DateTime<Utc>,
) -> HostResult<Matches> {
    lookup_with(packages, |query| {
        let reply = store.answer(&query, now).map_err(|_| unavailable());
        Box::pin(ready(reply))
    })
    .await
}

fn ids(matches: &Matches) -> Vec<Option<BTreeSet<String>>> {
    let packages = matches.packages.iter();
    packages.map(|known| known.advisory_ids.clone()).collect()
}

#[tokio::test]
async fn matches_advisories_to_exact_versions_across_pages() {
    let feeds = Feeds::start().await;
    let fixed = |id: &str, name: &str, version: &str| {
        let events = json!([{"introduced": "0"}, {"fixed": version}]);
        advisory(id, Ecosystem::Npm, name, &events)
    };
    let mut first = fixed("GHSA-1", "example", "1.5.0");
    let second = fixed("GHSA-2", "example", "2.0.0");
    let last = fixed("GHSA-3", "zz-last", "1.5.0");
    feeds.publish(
        Ecosystem::Npm,
        &[first.clone(), second.clone(), last.clone()],
    );
    let folder = tempfile::tempdir().unwrap();
    let store = feeds.store(folder.path());
    let now = Utc::now();
    store.refresh(now).await;

    let mut packages = vec![
        package(Ecosystem::Npm, "example", "1.0.0"),
        package(Ecosystem::Composer, "vendor/package", "dev-main"),
        package(Ecosystem::Npm, "example", "2.0.0"),
    ];
    let between = (0..4000).map(|index| {
        let name = format!("between-{index}");
        package(Ecosystem::Npm, &name, "1.0.0")
    });
    packages.extend(between);
    packages.push(package(Ecosystem::Npm, "zz-last", "1.0.0"));

    let parts = pages(&packages);
    assert!(parts.len() > 1);
    assert_eq!(parts.concat(), packages);
    for part in parts {
        assert!(serde_json::to_vec(part).unwrap().len() <= PAGE_BYTES + 2);
    }

    let both = Some(BTreeSet::from(["GHSA-1".into(), "GHSA-2".into()]));
    let matches = answered(&store, &packages, now).await.unwrap();
    assert!(matches.evidence().is_some());
    assert_eq!(matches.feeds.len(), 2);
    let found = ids(&matches);
    assert_eq!(found[..3], [both.clone(), None, Some(BTreeSet::new())]);
    assert!(
        found[3..4003]
            .iter()
            .all(|ids| *ids == Some(BTreeSet::new()))
    );
    assert_eq!(found[4003..], [Some(BTreeSet::from(["GHSA-3".into()]))]);

    // A failed or cut off download leaves the last good copy: what it names holds, and nothing is clean.
    let later = now + TimeDelta::hours(25);
    for failure in [Failure::Refused, Failure::Interrupted] {
        feeds.fail(Some(failure));
        store.refresh(later).await;
        let stale = answered(&store, &packages, later).await.unwrap();
        assert!(stale.evidence().is_none());
        assert_eq!(stale.feeds[1].revision, matches.feeds[1].revision);
        assert_eq!(ids(&stale)[..3], [both.clone(), None, None]);
    }

    // A withdrawn advisory goes with the next copy.
    feeds.fail(None);
    first["withdrawn"] = json!("2026-12-31T00:00:00Z");
    feeds.publish(Ecosystem::Npm, &[first, second, last]);
    let later = later + TimeDelta::hours(1);
    store.refresh(later).await;
    let matches = answered(&store, &packages, later).await.unwrap();
    assert!(matches.evidence().is_some());
    assert_eq!(
        ids(&matches)[..3],
        [
            Some(BTreeSet::from(["GHSA-2".into()])),
            None,
            Some(BTreeSet::new())
        ]
    );

    // Without any copy everything is unknown.
    let folder = tempfile::tempdir().unwrap();
    let matches = answered(&feeds.store(folder.path()), &packages, later)
        .await
        .unwrap();
    assert!(matches.evidence().is_none());
    assert!(ids(&matches).iter().all(Option::is_none));
}

#[tokio::test]
async fn pages_of_different_copies_are_never_mixed() {
    let feed = |revision: &str| Feed {
        ecosystem: Ecosystem::Npm,
        state: FeedState::Current,
        source: "https://feeds.example/npm/all.zip".into(),
        revision: Some(revision.into()),
        published_at: None,
        checked_at: None,
        databases: Vec::new(),
    };
    let long = "x".repeat(PAGE_BYTES / 2);
    let packages =
        ["a", "b"].map(|name| package(Ecosystem::Npm, &format!("{name}{long}"), "1.0.0"));
    let run = async |revisions: &[&str]| {
        let asked = RefCell::new(revisions.iter());
        let matches = lookup_with(&packages, |query| {
            let reply = Reply {
                feeds: vec![feed(asked.borrow_mut().next().unwrap())],
                packages: vec![Match::default(); query.packages.len()],
            };
            Box::pin(ready(Ok(reply)))
        })
        .await;
        matches.map(|matches| matches.feeds[0].revision.clone().unwrap())
    };
    assert_eq!(run(&["1", "1"]).await.unwrap(), "1");
    assert_eq!(run(&["1", "2", "2", "2"]).await.unwrap(), "2");
    let refused = run(&["1", "2", "3", "4", "5", "6"]).await.unwrap_err();
    assert_eq!(refused.code, "dependencies.advisories_unavailable");
    assert_eq!(refused.status, 502);
}

#[tokio::test]
async fn an_answer_that_leaves_something_out_is_refused() {
    let packages = [package(Ecosystem::Npm, "example", "1.0.0")];
    for reply in [
        // It matched nothing, and it matched without a feed.
        Reply {
            feeds: Vec::new(),
            packages: Vec::new(),
        },
        Reply {
            feeds: Vec::new(),
            packages: vec![Match::default()],
        },
    ] {
        let refused = lookup_with(&packages, |_| Box::pin(ready(Ok(reply.clone()))))
            .await
            .unwrap_err();
        assert_eq!(refused.code, "dependencies.advisories_unavailable");
    }
}
