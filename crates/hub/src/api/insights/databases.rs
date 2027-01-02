//! The connections and slow queries of the database servers over time (`GET /api/v1/insights/databases`).
//!
//! The agent of each machine measures its servers by itself, so this read asks none of them. The Hub resolves which ones the caller
//! reaches and takes the time, and the node that runs Metrics answers from what was measured, as it does for the Dashboard. The Hub names
//! the servers and databases and adds nothing up.

use std::collections::{BTreeSet, HashMap};

use axum::{
    Extension, Json,
    extract::{Query as Parameters, rejection::QueryRejection},
};
use chrono::{DateTime, Utc};
use laravel::container::Inject;
use orbit_extension::{
    Host,
    dashboard::{
        Compared, Period, Reason,
        databases::{Database, Highest, Query, Reply, SLOW_SECONDS, Server},
    },
    insights::{Gap, MetricsSource, Reference},
};
use serde::Serialize;

use super::{
    Ask, Frame, SeriesView, SourceState, answered, in_time, number, routes::Sources, unanswered,
    whole_second,
};
use crate::{
    AppState,
    access::{self, Caller},
    api::{ApiError, ApiResult},
};

#[derive(Serialize)]
pub(super) struct Body {
    data: Databases,
}

pub(super) async fn show(
    state: Inject<AppState>,
    host: Inject<dyn Host>,
    Extension(caller): Extension<Caller>,
    ask: Result<Parameters<Ask>, QueryRejection>,
) -> ApiResult<Json<Body>> {
    let Parameters(ask) =
        ask.map_err(|_| ApiError::validation("period", "period must be 24h, 7d or 30d"))?;
    let data = read(&state, &*host, &caller, ask.period, Utc::now()).await?;
    Ok(Json(Body { data }))
}

/// The whole answer.
#[derive(Debug, Serialize)]
pub(crate) struct Databases {
    #[serde(flatten)]
    frame: Frame,
    sources: Sources,
    /// From how many seconds on a query is slow.
    slow_seconds: u32,
    /// The slow queries of all servers, or nothing for a caller who reaches none.
    series: Vec<SeriesView>,
    servers: Named<ServerView>,
    databases: Named<DatabaseView>,
}

/// The first of those that the caller reaches.
#[derive(Debug, Serialize)]
struct Named<T> {
    found: Vec<T>,
    more: bool,
    /// Why some of their numbers could not be read.
    reasons: BTreeSet<Reason>,
}

/// What a row is about, whatever it says.
#[derive(Debug, Serialize)]
struct Row {
    #[serde(rename = "ref")]
    reference: Reference,
    /// The slug.
    name: String,
    driver: String,
    /// What it is on.
    target: Reference,
    /// The name or slug of that.
    place: String,
    /// Its own read. `None` without Hub access, which that needs.
    path: Option<String>,
}

#[derive(Debug, Serialize)]
struct ServerView {
    #[serde(flatten)]
    row: Row,
    connections: SeriesView,
    highest: Option<Highest>,
    limit: Option<u64>,
    slow_queries: Compared,
}

#[derive(Debug, Serialize)]
struct DatabaseView {
    #[serde(flatten)]
    row: Row,
    slow_queries: Compared,
}

/// What `caller` sees at `now`, in whole seconds.
pub(crate) async fn read(
    state: &AppState,
    host: &dyn Host,
    caller: &Caller,
    period: Period,
    now: DateTime<Utc>,
) -> ApiResult<Databases> {
    let (fleet, servers, databases) = access::reached_databases(state, caller).await?;
    let query = Query {
        servers: servers
            .iter()
            .map(|one| Server {
                id: one.id,
                node: one.node_name.clone(),
                since: one.since,
            })
            .collect(),
        databases: databases
            .iter()
            .map(|one| Database {
                id: one.id,
                server: one.server,
                since: one.since,
            })
            .collect(),
        end: whole_second(now),
        period,
    };
    let metrics = laravel::resolve::<dyn MetricsSource>().await?;
    let reply = in_time(metrics.databases(host, &query)).await;
    let source = state_of(&reply);
    let reply = reply.unwrap_or_else(|gap| Reply::gap(&query, unanswered(gap)));

    let servers: HashMap<_, _> = servers.into_iter().map(|one| (one.id, one)).collect();
    let databases: HashMap<_, _> = databases.into_iter().map(|one| (one.id, one)).collect();
    let path = |of: &str, slug: &str| fleet.then(|| format!("/api/v1/{of}/{slug}"));
    let found = reply.servers.found.into_iter().filter_map(|one| {
        let server = servers.get(&one.id)?;
        Some(ServerView {
            row: Row {
                reference: Reference::DatabaseServer(server.id),
                name: server.slug.clone(),
                driver: server.driver.clone(),
                target: Reference::Node(server.node),
                place: server.node_name.clone(),
                path: path("database-servers", &server.slug),
            },
            connections: one.connections.into(),
            highest: one.highest,
            limit: one.limit.map(|limit| limit as u64),
            slow_queries: one.slow_queries,
        })
    });
    let servers_view = Named {
        found: found.collect(),
        more: reply.servers.more,
        reasons: reply.servers.reasons,
    };
    let found = reply.databases.found.into_iter().filter_map(|one| {
        let database = databases.get(&one.id)?;
        let server = servers.get(&database.server)?;
        Some(DatabaseView {
            row: Row {
                reference: Reference::Database(database.id),
                name: database.slug.clone(),
                driver: server.driver.clone(),
                target: Reference::DatabaseServer(server.id),
                place: server.slug.clone(),
                path: path("database-connections", &database.slug),
            },
            slow_queries: one.slow_queries,
        })
    });
    let databases_view = Named {
        found: found.collect(),
        more: reply.databases.more,
        reasons: reply.databases.reasons,
    };
    Ok(Databases {
        frame: Frame::new(period, fleet, query.end),
        sources: Sources { metrics: source },
        slow_seconds: SLOW_SECONDS,
        series: reply.series.into_iter().map(SeriesView::from).collect(),
        servers: servers_view,
        databases: databases_view,
    })
}

fn state_of(reply: &Result<Reply, Gap>) -> SourceState {
    match reply {
        Err(gap) => SourceState::unavailable(*gap),
        Ok(reply) => {
            let unread = !reply.servers.reasons.is_empty() || !reply.databases.reasons.is_empty();
            let parts = reply.counts().map(number);
            let parts = parts.chain(unread.then_some((false, false)));
            answered(parts, reply.counts(), reply.newest_scrape)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    const SAMPLE: &str = include_str!("../../../../../contracts/insights-databases.json");

    #[test]
    fn the_wire_sample_of_the_databases_is_the_one_in_the_docs_and_fits_the_schema() {
        let page = include_str!("../../../../../docs/api/insights/databases.mdx");
        assert!(page.contains(&format!("```json\n{SAMPLE}```")));
        let sample: Value = serde_json::from_str(SAMPLE).unwrap();
        super::super::tests::assert_fits("InsightsDatabases", &sample["data"]);
    }

    /// The numbers of the sample are ones that a read can give: the values of a window add up to it, the servers to all of them, the
    /// databases to no more, and each order follows from the numbers.
    #[test]
    fn the_wire_sample_of_the_databases_adds_up() {
        let sample: Value = serde_json::from_str(SAMPLE).unwrap();
        let data = &sample["data"];
        let number = |value: &Value| value.as_f64().unwrap_or(0.0);
        let found = |list: &str| data[list]["found"].as_array().unwrap().clone();
        for window in ["current", "previous"] {
            let all = &data["series"][0][window];
            let values = all["values"].as_array().unwrap();
            assert_eq!(values.len(), 24);
            let sum: f64 = values.iter().map(number).sum();
            assert_eq!(sum, number(&all["value"]), "{window}");
            let of = |list: &str| -> f64 {
                let own = found(list).into_iter();
                own.map(|one| number(&one["slow_queries"][window]["value"]))
                    .sum()
            };
            assert_eq!(of("servers"), sum, "{window}");
            assert!(of("databases") <= sum, "{window}");
        }
        let full = |one: &Value| number(&one["connections"]["current"]["value"]);
        assert!(found("servers").is_sorted_by(|a, b| full(a) >= full(b)));
        let slow = |one: &Value| {
            let value = &one["slow_queries"]["current"]["value"];
            value.as_f64().unwrap_or(-1.0)
        };
        assert!(found("databases").is_sorted_by(|a, b| slow(a) >= slow(b)));
        for one in found("servers") {
            let highest = number(&one["highest"]["value"]);
            let values = one["connections"]["current"]["values"].clone();
            let values = values.as_array().unwrap().iter().map(number);
            assert!(values.fold(0.0, f64::max) <= highest && highest <= 1.0);
        }
    }
}
