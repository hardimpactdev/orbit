//! Analytics' part of the Hub's Dashboard read: the distinct visitors of every tracked site whose Instance the caller may read.

use std::time::Duration;

use futures::{
    future::BoxFuture,
    stream::{self, StreamExt as _},
};
use laravel::db::Connection;
use orbit_extension::{
    Host, HostResult,
    dashboard::Query,
    insights::{Gap, Site, Sites, Visitors, VisitorsSource},
};
use tokio::time::Instant;
use uuid::Uuid;

use crate::{
    SLUG,
    plausible::{Plausible, stats::ReadError},
    stack, store, tracking,
};

/// How long all sites together may take. What was read by then stays.
const BUDGET: Duration = Duration::from_secs(10);
/// The most sites of one answer.
const MAX_SITES: usize = 50;
/// How many sites are asked about at once, with at most four requests each.
const CONCURRENCY: usize = 4;

pub(super) struct Source;

impl VisitorsSource for Source {
    fn sites<'a>(
        &'a self,
        host: &'a dyn Host,
        query: &'a Query,
        nodes: Option<&'a [Uuid]>,
    ) -> BoxFuture<'a, Result<Sites, Gap>> {
        Box::pin(async move {
            let enabled = host.extension_enabled(SLUG).await;
            if !enabled.map_err(|_| Gap::Unavailable)? {
                return Err(Gap::Disabled);
            }
            read(host, query, nodes).await.map_err(|_| Gap::Unavailable)
        })
    }
}

async fn read(host: &dyn Host, query: &Query, nodes: Option<&[Uuid]>) -> HostResult<Sites> {
    let until = Instant::now() + BUDGET;
    let db = host.database()?;
    let mut known = store::sites(&db, nodes, MAX_SITES + 1).await?;
    let more = known.len() > MAX_SITES;
    known.truncate(MAX_SITES);
    if known.is_empty() {
        return Ok(Sites::default());
    }
    let plausible = &connect(host, &db).await;
    let sites = known.into_iter().map(|(instance_id, site)| async move {
        let bound = host.route(&site.host).await;
        let ready = match (bound, plausible) {
            (Err(_), _) => Err(Gap::Unavailable),
            (Ok(route), _) if !route.as_ref().is_some_and(tracking::enabled) => Err(Gap::Unbound),
            (Ok(_), plausible) => plausible.as_ref().map_err(|gap| *gap),
        };
        let [current, previous] = match ready {
            Err(gap) => [nothing(gap), nothing(gap)],
            Ok(plausible) => {
                let read = |window| plausible.visitors(&site.domain, window, query.period, until);
                let (current, previous) =
                    tokio::join!(read(query.current()), read(query.previous()));
                [current, previous]
            }
        };
        Site {
            instance_id,
            domain: site.domain,
            current,
            previous,
        }
    });
    Ok(Sites {
        found: stream::iter(sites).buffered(CONCURRENCY).collect().await,
        more,
    })
}

const fn nothing(gap: Gap) -> Visitors {
    Visitors {
        total: Err(gap),
        buckets: Err(gap),
    }
}

/// The Plausible that Analytics runs, or why it cannot be asked about any site.
async fn connect(host: &dyn Host, db: &Connection) -> Result<Plausible, Gap> {
    let unavailable = |_| Gap::Unavailable;
    let placement = store::stack(db).await.map_err(unavailable)?;
    let placement = placement.ok_or(Gap::NotConfigured)?;
    let route = stack::route(host, &placement).await.map_err(unavailable)?;
    if route.is_none_or(|route| route.status != "active") {
        return Err(Gap::Unavailable);
    }
    let key = store::api_key(db).await.map_err(unavailable)?;
    let key = key.ok_or_else(|| ReadError::KEY_MISSING.gap())?;
    let connected = Plausible::connect(host, &placement, key).await;
    connected.map_err(|error| error.gap())
}
