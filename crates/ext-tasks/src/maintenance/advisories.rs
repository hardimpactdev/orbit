//! Asks the Metrics node which public advisories affect locked packages.
//!
//! The node matches them in its own copy of whole public feeds ([`orbit_proto::advisories`]), so no name or version of a package
//! goes anywhere outside the fleet. This extension has no HTTP client to send one with. Without an answer there is a refusal and
//! no other way to ask.

use std::collections::BTreeMap;

use futures::future::BoxFuture;
use orbit_extension::{Host, HostResult, Refusal};
use orbit_proto::{
    advisories::{
        Assess, Assessment, CatalogState, Feed, FeedState, Match, PAGE_BYTES, Query, Reply, Ruling,
        Subject,
    },
    dependencies::{Ecosystem, Inventory, Package},
};

use serde::Serialize;

use super::insights;

/// How often the pages are asked again when the node got a new copy of a feed between them.
const TRIES: usize = 3;

/// The revision of each feed.
pub(super) type Revisions = BTreeMap<Ecosystem, String>;

/// What the node's feeds say about packages.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Matches {
    /// The feed of every ecosystem among the packages that come from its public registry.
    pub(super) feeds: Vec<Feed>,
    /// One for each package, in their order.
    pub(super) packages: Vec<Match>,
}

impl Matches {
    /// The feeds that prove the matches. `None` when one of them does not.
    pub(super) fn evidence(&self) -> Option<Revisions> {
        let current = current(&self.feeds);
        (current.len() == self.feeds.len()).then_some(current)
    }
}

/// The revisions of those of `feeds` that are current.
fn current(feeds: &[Feed]) -> Revisions {
    feeds
        .iter()
        .filter(|feed| feed.state == FeedState::Current)
        .filter_map(|feed| Some((feed.ecosystem, feed.revision.clone()?)))
        .collect()
}

/// Has the Metrics node check its feeds if that is due. It does not depend on any Project, package or maintenance setting, so
/// what the node downloads says nothing about them.
///
/// Answers the feeds that are current now, which are none without a node.
pub(crate) async fn refresh() -> HostResult<Revisions> {
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(crate::database_error)?;
    Ok(match insights::node(&*host).await? {
        Some(node) => current(&host.metrics_advisories_refresh(&node).await?),
        None => Revisions::new(),
    })
}

/// What is known of each package of `inventory`. Of one that may come from another registry that is nothing, and the node is not
/// asked: a public package with the same name can be another one.
pub(super) async fn lookup(host: &dyn Host, inventory: &Inventory) -> HostResult<Matches> {
    let public: Vec<_> = inventory
        .packages
        .iter()
        .map(|package| inventory.is_public(package))
        .collect();
    let asked: Vec<_> = inventory
        .packages
        .iter()
        .zip(&public)
        .filter(|(_, public)| **public)
        .map(|(package, _)| package.clone())
        .collect();
    let Matches { feeds, packages } = ask(host, &asked).await?;
    let mut known = packages.into_iter();
    let packages = public
        .into_iter()
        .map(|public| if public { known.next() } else { None }.unwrap_or_default())
        .collect();
    Ok(Matches { feeds, packages })
}

async fn ask(host: &dyn Host, packages: &[Package]) -> HostResult<Matches> {
    if packages.is_empty() {
        return Ok(Matches::default());
    }
    let node = insights::node(host).await?.ok_or_else(|| {
        Refusal::new(
            502,
            "dependencies.advisories_unavailable",
            "The Metrics node matches the vulnerability advisories. Enable Metrics to use them.",
        )
    })?;
    let node = node.as_str();
    lookup_with(packages, |query| {
        Box::pin(async move { host.metrics_advisories(node, &query).await })
    })
    .await
}

async fn lookup_with<'a>(
    packages: &[Package],
    ask: impl Fn(Query) -> BoxFuture<'a, HostResult<Reply>>,
) -> HostResult<Matches> {
    let pages = pages(packages);
    'tries: for _ in 0..TRIES {
        let mut matches = Matches::default();
        for page in &pages {
            let reply = ask(Query {
                packages: page.to_vec(),
            })
            .await?;
            let covered = page.iter().all(|package| {
                let mut feeds = reply.feeds.iter();
                feeds.any(|feed| feed.ecosystem == package.ecosystem)
            });
            if reply.packages.len() != page.len() || !covered {
                return Err(unavailable());
            }
            for feed in reply.feeds {
                let mut known = matches.feeds.iter();
                match known.find(|known| known.ecosystem == feed.ecosystem) {
                    Some(known) if *known == feed => {}
                    Some(_) => continue 'tries,
                    None => matches.feeds.push(feed),
                }
            }
            matches.packages.extend(reply.packages);
        }
        return Ok(matches);
    }
    Err(unavailable())
}

/// What the node's catalogs say about subjects.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Assessed {
    /// How each catalog is.
    pub(super) catalogs: Vec<CatalogState>,
    /// For each subject whether anything is known of it.
    pub(super) comparable: Vec<bool>,
    pub(super) rulings: Vec<Ruling>,
}

/// Has the Metrics node `node` rule on `subjects`. They go nowhere else, and without one it tells how its catalogs are.
pub(super) async fn assess(
    host: &dyn Host,
    node: &str,
    subjects: &[Subject],
) -> HostResult<Assessed> {
    assess_with(subjects, |call| {
        Box::pin(async move { host.metrics_advisories_assess(node, &call).await })
    })
    .await
}

async fn assess_with<'a>(
    subjects: &[Subject],
    ask: impl Fn(Assess) -> BoxFuture<'a, HostResult<Assessment>>,
) -> HostResult<Assessed> {
    let pages = pages(subjects);
    'tries: for _ in 0..TRIES {
        let mut all = Assessed::default();
        for page in &pages {
            let first = all.comparable.len();
            let mut skip = 0;
            loop {
                let answer = ask(Assess {
                    subjects: page.to_vec(),
                    skip,
                })
                .await?;
                let fits = |ruling: &Ruling| ruling.subject < page.len();
                let goes_on = !answer.more || !answer.rulings.is_empty();
                if answer.comparable.len() != page.len()
                    || !answer.rulings.iter().all(fits)
                    || !goes_on
                {
                    return Err(unavailable());
                }
                if all.catalogs.is_empty() {
                    all.catalogs = answer.catalogs;
                } else if all.catalogs != answer.catalogs {
                    continue 'tries;
                }
                if skip == 0 {
                    all.comparable.extend(answer.comparable);
                }
                skip += answer.rulings.len();
                all.rulings
                    .extend(answer.rulings.into_iter().map(|ruling| Ruling {
                        subject: first + ruling.subject,
                        ..ruling
                    }));
                if !answer.more {
                    break;
                }
            }
        }
        return Ok(all);
    }
    Err(unavailable())
}

/// `packages` in parts that each fit in one question.
fn pages<T: Serialize>(packages: &[T]) -> Vec<&[T]> {
    let mut pages = Vec::new();
    let mut start = 0;
    let mut bytes = 0;
    for (index, package) in packages.iter().enumerate() {
        let size = serde_json::to_vec(package).map_or(PAGE_BYTES, |json| json.len() + 1);
        if bytes + size > PAGE_BYTES && index > start {
            pages.push(&packages[start..index]);
            start = index;
            bytes = 0;
        }
        bytes += size;
    }
    pages.push(&packages[start..]);
    pages
}

fn unavailable() -> Refusal {
    Refusal::new(
        502,
        "dependencies.advisories_unavailable",
        "Could not read the vulnerability advisories.",
    )
}

#[cfg(test)]
pub(super) mod tests;
