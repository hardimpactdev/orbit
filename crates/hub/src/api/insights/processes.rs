//! Processes over time (`GET /api/v1/insights/processes`): their restarts, and which used most CPU and memory.
//!
//! The machines measure by Process. The Hub resolves which Processes the caller reaches and takes the time, and the node that runs
//! Metrics reads what was measured of these, as it does for the Dashboard. The Hub names them and adds nothing up.

use std::collections::{BTreeSet, HashMap};

use axum::{
    Extension, Json,
    extract::{Query as Parameters, rejection::QueryRejection},
};
use chrono::Utc;
use laravel::container::Inject;
use orbit_extension::{
    Host,
    dashboard::{
        Compared, Reason,
        processes::{Highest, OverTime, Query, Reply},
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
    db::access::ReachedProcess,
};

#[derive(Serialize)]
pub(super) struct Body {
    data: Processes,
}

#[derive(Debug, Serialize)]
struct Processes {
    #[serde(flatten)]
    frame: Frame,
    sources: Sources,
    /// The restarts of all Processes, or nothing for a caller who reaches none.
    series: Vec<SeriesView>,
    /// The Processes with the highest CPU, over time.
    cpu: Vec<OverTimeView>,
    /// Those with the most memory.
    memory: Vec<OverTimeView>,
    processes: ListView,
}

/// What a Process is called, and what has it.
#[derive(Debug, Clone, Serialize)]
struct Named {
    #[serde(rename = "ref")]
    reference: Reference,
    name: String,
    /// The node or the Instance.
    target: Reference,
    target_name: String,
    place: String,
}

impl From<ReachedProcess> for Named {
    fn from(one: ReachedProcess) -> Self {
        Self {
            reference: Reference::Process(one.process.id),
            name: one.name,
            target: one
                .process
                .instance
                .map_or(Reference::Node(one.node), Reference::Instance),
            target_name: one.target_name,
            place: one.place,
        }
    }
}

#[derive(Debug, Serialize)]
struct OverTimeView {
    #[serde(flatten)]
    named: Named,
    series: SeriesView,
}

/// The Processes behind the numbers, each by its best place in any of them.
#[derive(Debug, Serialize)]
struct ListView {
    found: Vec<ProcessView>,
    more: bool,
    /// Why some of the numbers could not be read.
    reasons: BTreeSet<Reason>,
}

#[derive(Debug, Serialize)]
struct ProcessView {
    #[serde(flatten)]
    named: Named,
    restarts: Compared,
    cpu: Highest,
    memory: Highest,
}

pub(super) async fn show(
    state: Inject<AppState>,
    host: Inject<dyn Host>,
    Extension(caller): Extension<Caller>,
    ask: Result<Parameters<Ask>, QueryRejection>,
) -> ApiResult<Json<Body>> {
    let Parameters(ask) =
        ask.map_err(|_| ApiError::validation("period", "period must be 24h, 7d or 30d"))?;
    let (fleet, reached) = access::reached_processes(&state, &caller).await?;
    let query = Query {
        processes: reached.iter().map(|one| one.process.clone()).collect(),
        end: whole_second(Utc::now()),
        period: ask.period,
    };
    let metrics = laravel::resolve::<dyn MetricsSource>().await?;
    let reply = in_time(metrics.processes(&*host, &query)).await;
    let source = state_of(&reply);
    let reply = reply.unwrap_or_else(|gap| Reply::gap(&query, unanswered(gap)));
    // The answer was checked to name no other Process than these.
    let names: HashMap<i64, Named> = reached
        .into_iter()
        .map(|one| (one.process.id, one.into()))
        .collect();
    let over_time = |all: Vec<OverTime>| {
        let all = all.into_iter().filter_map(|one| {
            Some(OverTimeView {
                named: names.get(&one.id)?.clone(),
                series: one.series.into(),
            })
        });
        all.collect()
    };
    let found = reply.processes.found.into_iter().filter_map(|one| {
        Some(ProcessView {
            named: names.get(&one.id)?.clone(),
            restarts: one.restarts,
            cpu: one.cpu,
            memory: one.memory,
        })
    });
    let data = Processes {
        frame: Frame::new(ask.period, fleet, query.end),
        sources: Sources { metrics: source },
        series: reply.series.into_iter().map(SeriesView::from).collect(),
        cpu: over_time(reply.cpu),
        memory: over_time(reply.memory),
        processes: ListView {
            found: found.collect(),
            more: reply.processes.more,
            reasons: reply.processes.reasons,
        },
    };
    Ok(Json(Body { data }))
}

fn state_of(reply: &Result<Reply, Gap>) -> SourceState {
    match reply {
        Err(gap) => SourceState::unavailable(*gap),
        Ok(reply) => {
            let unread = !reply.processes.reasons.is_empty();
            let parts = reply.counts().map(number);
            let parts = parts.chain(unread.then_some((false, false)));
            answered(parts, reply.counts(), reply.newest_scrape)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    /// The sample is the one in the guide and as documented. What its rows over time say is in the list too, and the values of a window
    /// make its number.
    #[test]
    fn the_wire_sample_of_the_processes_is_the_one_in_the_docs_and_adds_up() {
        let sample = include_str!("../../../../../contracts/insights-processes.json");
        let page = include_str!("../../../../../docs/api/insights/processes.mdx");
        assert!(page.contains(&format!("```json\n{sample}```")));
        let sample: Value = serde_json::from_str(sample).unwrap();
        let data = &sample["data"];
        super::super::tests::assert_fits("InsightsProcesses", data);

        let list = |value: &Value| value.as_array().unwrap().clone();
        let number = |value: &Value| value.as_f64().unwrap_or(0.0);
        let values = |window: &Value| -> Vec<f64> {
            let values: Vec<_> = list(&window["values"]).iter().map(number).collect();
            assert_eq!(values.len(), 24);
            values
        };
        let found = list(&data["processes"]["found"]);
        for window in ["current", "previous"] {
            let all = &data["series"][0][window];
            let own = found
                .iter()
                .map(|one| number(&one["restarts"][window]["value"]));
            assert_eq!(own.sum::<f64>(), number(&all["value"]));
            assert_eq!(values(all).iter().sum::<f64>(), number(&all["value"]));
        }
        for measure in ["cpu", "memory"] {
            let rows = list(&data[measure]);
            let highest = rows
                .iter()
                .map(|row| number(&row["series"]["current"]["value"]));
            assert!(highest.is_sorted_by(|one, next| one >= next));
            for row in rows {
                let own = found.iter().find(|one| one["ref"] == row["ref"]).unwrap();
                for window in ["current", "previous"] {
                    let shown = &row["series"][window];
                    let highest = values(shown).into_iter().fold(0.0, f64::max);
                    assert_eq!(number(&shown["value"]), highest);
                    assert_eq!(own[measure][window]["value"], shown["value"]);
                }
            }
        }
    }
}
