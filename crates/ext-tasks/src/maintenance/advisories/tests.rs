use std::{cell::RefCell, collections::BTreeSet, future::ready};

use chrono::{DateTime, TimeDelta, Utc};
use orbit_agent::advisories::{
    Store,
    fixture::{Failure, Feeds, advisory},
};
use orbit_proto::{
    advisories::{
        Catalog,
        Verdict::{Affected, NotAffected, Unknown, Unlisted, Withdrawn},
    },
    dependencies::Ecosystem,
};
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

/// What the Hub gets from that node for subjects.
pub(in crate::maintenance) async fn assessed(
    store: &Store,
    subjects: &[Subject],
    now: DateTime<Utc>,
) -> HostResult<Assessed> {
    assess_with(subjects, |call| {
        let answer = store.assess(&call, now).map_err(|_| unavailable());
        Box::pin(ready(answer))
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
    first["aliases"] = json!(["CVE-1"]);
    first["related"] = json!(["CVE-2"]);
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

    // An assessment rules on the same versions across its pages, and tells the names of each advisory and nothing that is only
    // related.
    let subjects: Vec<_> = packages
        .iter()
        .map(|package| Subject {
            catalog: package.ecosystem.into(),
            release: None,
            name: package.name.clone(),
            version: package.version.clone(),
            ids: BTreeSet::from(["GHSA-1".to_owned()]),
        })
        .collect();
    assert!(super::pages(&subjects).len() > 1);
    let rules = |assessed: &Assessed, of: usize| {
        let rulings = assessed.rulings.iter();
        let rulings = rulings.filter(|ruling| ruling.subject == of);
        rulings
            .map(|ruling| (ruling.id.clone(), ruling.verdict))
            .collect::<Vec<_>>()
    };
    let rulings = async |store: &Store, now| {
        let assessed = assessed(store, &subjects, now).await.unwrap();
        let last = subjects.len() - 1;
        let of = [0, 1, 2, last].map(|of| rules(&assessed, of));
        (assessed, of)
    };
    let (one, two, three) = (
        "GHSA-1".to_owned(),
        "GHSA-2".to_owned(),
        "GHSA-3".to_owned(),
    );
    let (assessment, of) = rulings(&store, now).await;
    assert_eq!(
        of,
        [
            vec![(one.clone(), Affected), (two.clone(), Affected)],
            vec![(one.clone(), Unknown)],
            vec![(one.clone(), NotAffected)],
            vec![(one.clone(), Unlisted), (three, Affected)],
        ]
    );
    let record = assessment.rulings[0].record.as_ref().unwrap();
    assert_eq!(record.aliases, BTreeSet::from(["CVE-1".to_owned()]));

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
    let (_, of) = rulings(&store, later).await;
    assert_eq!(of[0], [(one.clone(), Withdrawn), (two, Affected)]);

    // Without any copy everything is unknown.
    let folder = tempfile::tempdir().unwrap();
    let matches = answered(&feeds.store(folder.path()), &packages, later)
        .await
        .unwrap();
    assert!(matches.evidence().is_none());
    assert!(ids(&matches).iter().all(Option::is_none));
    let (assessment, of) = rulings(&feeds.store(folder.path()), later).await;
    assert!(assessment.comparable.iter().all(|comparable| !comparable));
    assert_eq!(of, [(); 4].map(|()| vec![(one.clone(), Unknown)]));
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
async fn an_assessment_of_different_copies_is_made_again_or_refused() {
    let subjects = ["a", "b"].map(|name| Subject {
        catalog: Catalog::Npm,
        release: None,
        name: format!("{name}{}", "x".repeat(PAGE_BYTES / 2)),
        version: "1.0.0".into(),
        ids: BTreeSet::new(),
    });
    let run = async |revisions: &[&str]| {
        let asked = RefCell::new(revisions.iter());
        let assessed = assess_with(&subjects, |call| {
            let state = CatalogState {
                catalog: Catalog::Npm,
                state: FeedState::Current,
                source: "https://feeds.example/npm/all.zip".into(),
                revision: Some((*asked.borrow_mut().next().unwrap()).into()),
                published_at: None,
                checked_at: None,
            };
            let ruling = Ruling {
                subject: 0,
                id: format!("GHSA-{}", call.skip),
                verdict: Affected,
                fixed_version: None,
                record: None,
            };
            Box::pin(ready(Ok(Assessment {
                catalogs: vec![state],
                comparable: vec![true; call.subjects.len()],
                rulings: vec![ruling],
                more: call.skip == 0,
            })))
        });
        assessed.await.map(|assessed| {
            let rulings = assessed.rulings.iter();
            let rulings = rulings.map(|ruling| (ruling.subject, ruling.id.clone()));
            let revision = assessed.catalogs[0].revision.clone().unwrap();
            (
                revision,
                assessed.comparable.len(),
                rulings.collect::<Vec<_>>(),
            )
        })
    };
    // Two subjects, each in a question of its own with two answers.
    let all = [(0, "GHSA-0"), (0, "GHSA-1"), (1, "GHSA-0"), (1, "GHSA-1")];
    let all: Vec<_> = all.map(|(of, id)| (of, id.to_owned())).into();
    assert_eq!(run(&["1"; 4]).await.unwrap(), ("1".into(), 2, all.clone()));
    let again = ["1", "1", "2", "2", "2", "2", "2"];
    assert_eq!(run(&again).await.unwrap(), ("2".into(), 2, all));
    let refused = run(&["1", "2", "3", "4", "5", "6"]).await.unwrap_err();
    assert_eq!(refused.code, "dependencies.advisories_unavailable");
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
