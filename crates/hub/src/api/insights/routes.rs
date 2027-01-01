//! The requests to Routes and their failed answers over time (`GET /api/v1/insights/routes`).
//!
//! Every machine counts for itself, by Route. The Hub resolves which Routes the caller reaches and takes the time, and the node that runs
//! Metrics adds up what the machines counted for these, as it does for the Dashboard. The Hub names them and adds nothing up.

use std::collections::{BTreeSet, HashMap};

use axum::{
    Extension, Json,
    extract::{Query as Parameters, rejection::QueryRejection},
};
use chrono::{DateTime, TimeDelta, Utc};
use laravel::container::Inject;
use orbit_extension::{
    Host,
    dashboard::{
        Compared, Period, Reason, Window,
        routes::{Domains, Query, Reply},
    },
    insights::{Gap, MetricsSource, Reference},
};
use serde::Serialize;

use super::{Ask, Reached, SeriesView, SourceState, answered, in_time, number, unanswered};
use crate::{
    AppState,
    access::{self, Caller},
    api::{ApiError, ApiResult},
};

#[derive(Serialize)]
pub(super) struct Body {
    data: Requests,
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

/// The whole answer. Everything in it is about the time [`Self::end`].
#[derive(Debug, Serialize)]
pub(crate) struct Requests {
    period: Period,
    scope: Reached,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    step_seconds: i64,
    /// How many numbers each series has in each window.
    buckets: usize,
    /// Whether the window ends before its last bucket does.
    last_partial: bool,
    previous: Window,
    sources: Sources,
    /// All requests and the failed ones, or nothing for a caller who reaches no Route.
    series: Vec<SeriesView>,
    domains: DomainsView,
}

#[derive(Debug, Serialize)]
struct Sources {
    metrics: SourceState,
}

/// The domains behind the requests, those with most failures first.
#[derive(Debug, Serialize)]
struct DomainsView {
    found: Vec<DomainView>,
    more: bool,
    /// Why the requests, the failures or both could not be read.
    reasons: BTreeSet<Reason>,
}

#[derive(Debug, Serialize)]
struct DomainView {
    #[serde(rename = "ref")]
    reference: Reference,
    /// The domain.
    name: String,
    requests: Compared,
    failed: Compared,
}

/// What `caller` sees at `now`, in whole seconds.
pub(crate) async fn read(
    state: &AppState,
    host: &dyn Host,
    caller: &Caller,
    period: Period,
    now: DateTime<Utc>,
) -> ApiResult<Requests> {
    let (fleet, reached) = access::reached_routes(state, caller).await?;
    let named = reached.into_iter().map(|(route, domain)| {
        let name = (route.id, domain);
        (route, name)
    });
    let (routes, names): (Vec<_>, HashMap<_, _>) = named.unzip();
    let past = TimeDelta::nanoseconds(now.timestamp_subsec_nanos().into());
    let query = Query {
        routes,
        end: now - past,
        period,
    };
    let metrics = laravel::resolve::<dyn MetricsSource>().await?;
    let reply = in_time(metrics.routes(host, &query)).await;
    let source = state_of(&reply);
    let reply = reply.unwrap_or_else(|gap| Reply::gap(&query, unanswered(gap)));
    let window = query.current();
    let parts = window.split(period.bucket());
    Ok(Requests {
        period,
        scope: if fleet {
            Reached::Fleet
        } else {
            Reached::Granted
        },
        start: window.start,
        end: window.end,
        step_seconds: period.bucket().num_seconds(),
        buckets: parts.len(),
        last_partial: parts
            .last()
            .is_some_and(|last| last.end - last.start < period.bucket()),
        previous: period.previous(window.end),
        sources: Sources { metrics: source },
        series: reply.series.into_iter().map(SeriesView::from).collect(),
        domains: DomainsView::new(reply.domains, names),
    })
}

impl DomainsView {
    fn new(domains: Domains, mut names: HashMap<i64, String>) -> Self {
        let found = domains.found.into_iter().filter_map(|one| {
            Some(DomainView {
                reference: Reference::Route(one.id),
                name: names.remove(&one.id)?,
                requests: one.requests,
                failed: one.failed,
            })
        });
        Self {
            found: found.collect(),
            more: domains.more,
            reasons: domains.reasons,
        }
    }
}

fn state_of(reply: &Result<Reply, Gap>) -> SourceState {
    match reply {
        Err(gap) => SourceState::unavailable(*gap),
        Ok(reply) => {
            let unread = !reply.domains.reasons.is_empty();
            let parts = reply.counts().map(number);
            let parts = parts.chain(unread.then_some((false, false)));
            answered(parts, reply.counts(), reply.newest_scrape)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    #[test]
    fn the_wire_sample_of_the_routes_is_the_one_in_the_docs_and_fits_the_schema() {
        let sample = include_str!("../../../../../contracts/insights-routes.json");
        let page = include_str!("../../../../../docs/api/insights/routes.mdx");
        assert!(page.contains(&format!("```json\n{sample}```")));
        let sample: Value = serde_json::from_str(sample).unwrap();
        super::super::tests::assert_fits("InsightsRoutes", &sample["data"]);
        let document: Value =
            serde_json::from_str(include_str!("../../../../../docs/openapi.json")).unwrap();
        let read = &document["paths"]["/api/v1/insights/routes"]["get"];
        let answer = &read["responses"]["200"]["content"]["application/json"];
        assert_eq!(answer["examples"]["granted"]["value"], sample);
    }

    /// The numbers of the sample are ones that a read can give: the values of a window add up to it, the domains to no more than all
    /// of them, and each change and order follows from the numbers.
    #[test]
    fn the_wire_sample_of_the_routes_adds_up() {
        let sample = include_str!("../../../../../contracts/insights-routes.json");
        let sample: Value = serde_json::from_str(sample).unwrap();
        let data = &sample["data"];
        let number = |value: &Value| value.as_f64().unwrap_or(0.0);
        let domains = data["domains"]["found"].as_array().unwrap();
        for (series, field) in data["series"]
            .as_array()
            .unwrap()
            .iter()
            .zip(["requests", "failed"])
        {
            for window in ["current", "previous"] {
                let all = &series[window];
                let values = all["values"].as_array().unwrap();
                assert_eq!(values.len(), 24);
                assert_eq!(
                    values.iter().map(number).sum::<f64>(),
                    number(&all["value"])
                );
                let own = domains
                    .iter()
                    .map(|one| number(&one[field][window]["value"]));
                assert_eq!(own.sum::<f64>(), number(&all["value"]), "{field} {window}");
            }
        }
        let order = domains.iter().map(|one| {
            let value = |field: &str| one[field]["current"]["value"].as_f64().unwrap_or(-1.0);
            (value("failed"), value("requests"))
        });
        assert!(order.collect::<Vec<_>>().is_sorted_by(|a, b| a >= b));
    }
}
