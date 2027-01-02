//! What ran over time: the commands (`GET /api/v1/insights/activity`) and the runs of schedules (`GET /api/v1/insights/schedules`).
//!
//! The Hub counts both as they happen. Here it decides what the caller reaches and takes the time, and the node that runs Metrics
//! answers from the counters, as it does for the Dashboard. The Hub names the schedules and adds nothing up.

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
        runs::{About, By, CallerResults, CommandResults, List, Lists, Only, Query, Reply},
    },
    insights::{Gap, MetricsSource, Reference},
};
use orbit_proto::metrics::is_label;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    Ask, Frame, SeriesView, SourceState, answered, in_time, number, routes::Sources, unanswered,
    whole_second,
};
use crate::{
    AppState,
    access::{self, Caller},
    api::{ApiError, ApiResult},
    db::access::{ScheduleTarget, Scheduled},
};

#[derive(Serialize)]
pub(super) struct Body<T> {
    pub(super) data: T,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AskActivity {
    period: Period,
    by: Option<By>,
    name: Option<String>,
}

/// What an answer has beside its lists.
#[derive(Debug, Serialize)]
struct Head {
    #[serde(flatten)]
    frame: Frame,
    sources: Sources,
    series: Vec<SeriesView>,
}

#[derive(Debug, Serialize)]
pub(crate) struct Activity {
    #[serde(flatten)]
    head: Head,
    /// What the series are narrowed to.
    only: Option<Only>,
    commands: List<CommandResults>,
    callers: List<CallerResults>,
}

#[derive(Debug, Serialize)]
pub(crate) struct Schedules {
    #[serde(flatten)]
    head: Head,
    schedules: SchedulesView,
}

/// The schedules that ran, those with most failures first.
#[derive(Debug, Serialize)]
struct SchedulesView {
    found: Vec<ScheduleView>,
    more: bool,
    /// Why the numbers, the longest runs or both could not be read.
    reasons: BTreeSet<Reason>,
}

#[derive(Debug, Serialize)]
struct ScheduleView {
    #[serde(rename = "ref")]
    reference: Reference,
    name: String,
    /// The node, Instance or Project that has it.
    target: Reference,
    place: String,
    /// Its own read. `None` without Hub access, which that needs.
    path: Option<String>,
    finished: Compared,
    failed: Compared,
    longest: Compared,
}

/// Admission lets only a caller with Hub access in, who may list all commands.
pub(super) async fn activity(
    host: Inject<dyn Host>,
    ask: Result<Parameters<AskActivity>, QueryRejection>,
) -> ApiResult<Json<Body<Activity>>> {
    let invalid = |_| {
        ApiError::validation(
            "period",
            "period must be 24h, 7d or 30d, and by, if any, command or caller with a name",
        )
    };
    let Parameters(ask) = ask.map_err(invalid)?;
    let only = match (ask.by, ask.name) {
        (None, None) => None,
        (Some(by), Some(name)) if is_label(&name) => Some(Only { by, name }),
        _ => {
            return Err(ApiError::validation(
                "name",
                "by and name go together, and name is the name of a command or a caller",
            ));
        }
    };
    let about = About::Activity { only: only.clone() };
    let (head, lists) = read(&*host, true, about, ask.period, Utc::now()).await?;
    let Lists::Activity { commands, callers } = lists else {
        return Err(other_lists());
    };
    let data = Activity {
        head,
        only,
        commands,
        callers,
    };
    Ok(Json(Body { data }))
}

/// The answer was checked against its question, so this is a mistake in that.
fn other_lists() -> ApiError {
    laravel::Error::msg("what ran was answered with the lists of another question").into()
}

pub(super) async fn schedules(
    state: Inject<AppState>,
    host: Inject<dyn Host>,
    Extension(caller): Extension<Caller>,
    ask: Result<Parameters<Ask>, QueryRejection>,
) -> ApiResult<Json<Body<Schedules>>> {
    let Parameters(ask) =
        ask.map_err(|_| ApiError::validation("period", "period must be 24h, 7d or 30d"))?;
    let (fleet, reached) = access::reached_schedules(&state, &caller).await?;
    let about = About::Schedules {
        fleet,
        ids: reached.iter().map(|one| one.id).collect(),
    };
    let (head, lists) = read(&*host, fleet, about, ask.period, Utc::now()).await?;
    let Lists::Schedules { schedules } = lists else {
        return Err(other_lists());
    };
    let mut named: HashMap<Uuid, Scheduled> =
        reached.into_iter().map(|one| (one.id, one)).collect();
    let found = schedules.found.into_iter().filter_map(|one| {
        let Scheduled {
            id,
            name,
            target,
            place,
        } = named.remove(&one.id)?;
        let (reference, target, path) = match target {
            ScheduleTarget::Project(project) => (
                Reference::ProjectSchedule(id),
                Reference::Project(project),
                format!("/api/v1/projects/{place}/schedules/{name}"),
            ),
            ScheduleTarget::Node(node) => (
                Reference::Schedule(id),
                Reference::Node(node),
                format!("/api/v1/schedules/{id}"),
            ),
            ScheduleTarget::Instance(instance) => (
                Reference::Schedule(id),
                Reference::Instance(instance),
                format!("/api/v1/schedules/{id}"),
            ),
        };
        Some(ScheduleView {
            reference,
            name,
            target,
            place,
            path: fleet.then_some(path),
            finished: one.finished,
            failed: one.failed,
            longest: one.longest,
        })
    });
    let schedules = SchedulesView {
        found: found.collect(),
        more: schedules.more,
        reasons: schedules.reasons,
    };
    Ok(Json(Body {
        data: Schedules { head, schedules },
    }))
}

/// What the Metrics node says `about` the time `now`, in whole seconds.
async fn read(
    host: &dyn Host,
    fleet: bool,
    about: About,
    period: Period,
    now: DateTime<Utc>,
) -> ApiResult<(Head, Lists)> {
    let query = Query {
        about,
        end: whole_second(now),
        period,
    };
    let metrics = laravel::resolve::<dyn MetricsSource>().await?;
    let reply = in_time(metrics.runs(host, &query)).await;
    let source = state_of(&reply);
    let reply = reply.unwrap_or_else(|gap| Reply::gap(&query, unanswered(gap)));
    let head = Head {
        frame: Frame::new(period, fleet, query.end),
        sources: Sources { metrics: source },
        series: reply.series.into_iter().map(SeriesView::from).collect(),
    };
    Ok((head, reply.lists))
}

fn state_of(reply: &Result<Reply, Gap>) -> SourceState {
    match reply {
        Err(gap) => SourceState::unavailable(*gap),
        Ok(reply) => {
            let unread = !reply.lists.reasons().is_empty();
            let parts = reply.counts().map(number);
            let parts = parts.chain(unread.then_some((false, false)));
            answered(parts, reply.counts(), reply.newest_scrape)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    const ACTIVITY: &str = include_str!("../../../../../contracts/insights-activity.json");
    const SCHEDULES: &str = include_str!("../../../../../contracts/insights-schedules.json");

    #[test]
    fn the_wire_samples_of_what_ran_are_the_ones_in_the_docs_and_fit_the_schema() {
        let activity = include_str!("../../../../../docs/api/insights/activity.mdx");
        let schedules = include_str!("../../../../../docs/api/insights/schedules.mdx");
        for (name, sample, page) in [
            ("InsightsActivity", ACTIVITY, activity),
            ("InsightsSchedules", SCHEDULES, schedules),
        ] {
            assert!(page.contains(&format!("```json\n{sample}```")), "{name}");
            let sample: Value = serde_json::from_str(sample).unwrap();
            super::super::tests::assert_fits(name, &sample["data"]);
        }
    }

    /// The values of a window add up to it, and so do the names of each list.
    #[test]
    fn the_wire_samples_of_what_ran_add_up() {
        let number = |value: &Value| value.as_f64().unwrap_or(0.0);
        for (sample, lists) in [
            (ACTIVITY, &["commands", "callers"][..]),
            (SCHEDULES, &["schedules"]),
        ] {
            let sample: Value = serde_json::from_str(sample).unwrap();
            let data = &sample["data"];
            for (at, field) in ["finished", "failed"].into_iter().enumerate() {
                for window in ["current", "previous"] {
                    let all = &data["series"][at][window];
                    let values = all["values"].as_array().unwrap();
                    assert_eq!(values.len(), 24);
                    let sum: f64 = values.iter().map(number).sum();
                    assert_eq!(sum, number(&all["value"]), "{field} {window}");
                    for list in lists {
                        let found = data[*list]["found"].as_array().unwrap().iter();
                        let own = found.map(|one| number(&one[field][window]["value"]));
                        assert_eq!(own.sum::<f64>(), sum, "{list} {field} {window}");
                    }
                }
            }
        }
    }
}
