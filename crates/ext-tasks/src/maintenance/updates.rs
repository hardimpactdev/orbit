//! Updates that the downloaded advisory feeds prove to exist.
//!
//! No registry is asked for the latest release: that request would name the package. The public feeds name the releases that
//! fixed something, so a package has an update when one of those is above its locked version and no advisory affects it. Of a
//! package without one, nothing is known: it is not said to be up to date.

use std::collections::BTreeSet;

use orbit_proto::{advisories::Match, dependencies::Package};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Update {
    #[serde(flatten)]
    pub(super) package: Package,
    /// The newest release that the feeds name.
    pub(super) latest: String,
}

/// The known updates of `packages`, whose matches are in the same order.
pub(super) fn known(packages: &[Package], matches: &[Match]) -> BTreeSet<Update> {
    packages
        .iter()
        .zip(matches)
        .filter_map(|(package, known)| {
            Some(Update {
                package: package.clone(),
                latest: known.update.clone()?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use chrono::{TimeDelta, Utc};
    use orbit_agent::advisories::fixture::{Failure, Feeds, advisory};
    use orbit_proto::dependencies::Ecosystem;
    use serde_json::json;

    use super::super::advisories::tests::{answered, package};
    use super::*;

    #[tokio::test]
    async fn private_npm_packages_read_as_unpublished_without_failing_the_tick() {
        let feeds = Feeds::start().await;
        let events = json!([{"introduced": "1.3.5"}, {"fixed": "1.4.0"}]);
        feeds.publish(
            Ecosystem::Npm,
            &[advisory("GHSA-1", Ecosystem::Npm, "@acme/tool", &events)],
        );
        let folder = tempfile::tempdir().unwrap();
        let store = feeds.store(folder.path());
        let packages = [
            package(Ecosystem::Npm, "@customer/private", "1.0.0"),
            package(
                Ecosystem::Npm,
                "@customer/linked",
                "workspace:packages/linked",
            ),
            package(Ecosystem::Npm, "@acme/tool", "1.3.0"),
        ];
        let public = Update {
            package: packages[2].clone(),
            latest: "1.4.0".into(),
        };

        // Before the first download nothing is known of any package, and the tick may not go on with that.
        let now = Utc::now();
        let missing = answered(&store, &packages, now).await.unwrap();
        assert!(missing.evidence().is_none());
        assert!(known(&packages, &missing.packages).is_empty());

        store.refresh(now).await;
        let current = answered(&store, &packages, now).await.unwrap();
        assert!(current.evidence().is_some());
        assert_eq!(
            known(&packages, &current.packages),
            BTreeSet::from([public])
        );
        let found: Vec<_> = current
            .packages
            .iter()
            .map(|known| known.advisory_ids.clone())
            .collect();
        // No public advisory names the private one. The linked one has no version to compare.
        assert_eq!(found, [Some(BTreeSet::new()), None, Some(BTreeSet::new())]);

        feeds.fail(Some(Failure::Refused));
        let later = now + TimeDelta::hours(25);
        store.refresh(later).await;
        assert!(
            answered(&store, &packages, later)
                .await
                .unwrap()
                .evidence()
                .is_none()
        );
        for request in feeds.requests() {
            let request = format!("{request:?}");
            for private in ["customer", "private", "linked", "acme", "1.3.0"] {
                assert!(!request.contains(private), "{request}");
            }
        }
    }
}
