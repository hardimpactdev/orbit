//! Asks the Metrics node which public advisories affect locked packages.
//!
//! The node matches them in its own copy of whole public feeds ([`orbit_proto::advisories`]), so no name or version of a package
//! goes anywhere outside the fleet. This extension has no HTTP client to send one with. Without an answer there is a refusal and
//! no other way to ask.

use futures::future::BoxFuture;
use orbit_extension::{Host, HostResult, Refusal};
use orbit_proto::{
    advisories::{Feed, FeedState, Match, PAGE_BYTES, Query, Reply},
    dependencies::Package,
};

use super::insights;

/// How often the pages are asked again when the node got a new copy of a feed between them.
const TRIES: usize = 3;

/// What the node's feeds say about packages.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Matches {
    /// The feed of every ecosystem among the packages.
    pub(super) feeds: Vec<Feed>,
    /// One for each package, in their order.
    pub(super) packages: Vec<Match>,
}

impl Matches {
    /// Whether the matches prove what is outdated and affected, and what is not.
    pub(super) fn complete(&self) -> bool {
        self.feeds
            .iter()
            .all(|feed| feed.state == FeedState::Current)
    }
}

/// Has the Metrics node check its feeds if that is due. It does not depend on any Project, package or maintenance setting, so
/// what the node downloads says nothing about them.
pub(crate) async fn refresh() -> HostResult<()> {
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(crate::database_error)?;
    if let Some(node) = insights::node(&*host).await? {
        host.metrics_advisories_refresh(&node).await?;
    }
    Ok(())
}

pub(super) async fn lookup(host: &dyn Host, packages: &[Package]) -> HostResult<Matches> {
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

/// `packages` in parts that each fit in one question.
fn pages(packages: &[Package]) -> Vec<&[Package]> {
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
