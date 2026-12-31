//! Task delivery insights: the Conn Tasks panel report of `GET /api/v1/task-insights`, and the rolling per-Project summary
//! ([`TaskInsights`]) that Metrics scrapes.
//!
//! The node that runs Metrics computes both from its copy of the task facts ([`super::facts`]). The Hub admits the caller, says
//! what the answer has to include, and passes it on as it is. It never computes either itself: while the node has no answer,
//! the request is refused ([`Unavailable`]).
//!
//! Both have every change that is on record at the request, or there is no answer. A person can repeat a refused report. Nobody
//! repeats a scrape, so that one waits a moment for a node that is about to get the change ([`facts::Follower::rolling`]).

use axum::{
    Json,
    extract::{Query, rejection::QueryRejection},
};
use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use laravel::container::Inject;
use orbit_extension::{
    Host, HostResult, Refusal,
    task_insights::{
        self, MetricsNode, Period, ProjectTaskInsights, Reply, Report, RollingReply, TaskInsights,
        Unavailable,
    },
};
use orbit_proto::conn::Usage;
use serde::{Deserialize, Serialize};

use super::facts;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Filters {
    #[serde(default)]
    period: Period,
    project_id: Option<i64>,
}

#[derive(Serialize)]
pub(super) struct Response {
    data: Report,
}

pub(super) async fn show(
    host: Inject<dyn Host>,
    query: Result<Query<Filters>, QueryRejection>,
) -> HostResult<Json<Response>> {
    let invalid = || {
        Refusal::new(
            422,
            "validation_failed",
            "Use period 1h, 3h, 6h, 12h, 24h, 7d, or 30d and a positive Project ID.",
        )
    };
    let Query(filters) = query.map_err(|_| invalid())?;
    if filters.project_id.is_some_and(|id| id < 1) {
        return Err(invalid());
    }
    require_enabled(&*host).await?;
    let node = node(&*host)
        .await?
        .ok_or_else(|| Unavailable::Metrics.refusal())?;
    let data = report(&*host, &node, &filters).await?;
    Ok(Json(Response { data }))
}

/// The identity of the node that computes the report. `None` while Metrics is off or placed on none.
pub(super) async fn node(host: &dyn Host) -> HostResult<Option<String>> {
    let metrics = laravel::resolve::<dyn MetricsNode>()
        .await
        .map_err(crate::database_error)?;
    metrics.find(host).await
}

/// The report of `node`, with every change that is on record now. A node that misses one has no answer yet: a request reads no
/// task history and sends none, as [`facts::tick`] does that.
async fn report(host: &dyn Host, node: &str, filters: &Filters) -> HostResult<Report> {
    let db = host.database()?;
    let head = facts::head(&db)
        .await
        .map_err(|error| read_failed(&error))?;
    let query = task_insights::Query {
        project_id: filters.project_id,
        period: filters.period,
        now: Utc::now(),
        epoch: head.epoch,
        revision: head.revision,
        deploying: facts::deploying(host, &db).await?,
    };
    match host.metrics_task_report(node, &query).await? {
        Reply::Report(report) if report.answers(&query) => Ok(*report),
        Reply::Report(_) => Err(Unavailable::Node.refusal()),
        Reply::Behind(_) => {
            let follower = laravel::resolve::<facts::Follower>()
                .await
                .map_err(crate::database_error)?;
            follower.ask_again();
            Err(Unavailable::CatchingUp.refusal())
        }
    }
}

async fn require_enabled(host: &dyn Host) -> HostResult<()> {
    if host.extension_enabled(crate::SLUG).await? {
        Ok(())
    } else {
        Err(Refusal::conflict(
            "extension.disabled",
            "The tasks extension is disabled.",
        ))
    }
}

fn read_failed(error: &laravel::Error) -> Refusal {
    tracing::error!(%error, "Could not read task insights");
    Refusal::new(500, "internal", "Could not read task insights.")
}

/// Asks the Metrics node for the rolling summary.
pub(super) struct Rolling;

impl TaskInsights for Rolling {
    fn rolling<'a>(
        &'a self,
        host: &'a dyn Host,
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, HostResult<Vec<ProjectTaskInsights>>> {
        Box::pin(async move {
            require_enabled(host).await?;
            let node = node(host)
                .await?
                .ok_or_else(|| Unavailable::Metrics.refusal())?;
            let follower = laravel::resolve::<facts::Follower>()
                .await
                .map_err(crate::database_error)?;
            let query = follower
                .rolling(&host.database()?, &node, now)
                .await
                .map_err(|error| read_failed(&error))?
                .ok_or_else(|| Unavailable::CatchingUp.refusal())?;
            match host.metrics_task_rolling(&node, &query).await? {
                RollingReply::Summary(summary) if summary.until == query.until => {
                    Ok(summary.projects)
                }
                RollingReply::Summary(_) => Err(Unavailable::Node.refusal()),
                RollingReply::Behind(_) => {
                    follower.ask_again();
                    Err(Unavailable::CatchingUp.refusal())
                }
            }
        })
    }
}

pub(super) fn json(value: &impl Serialize) -> laravel::Result<String> {
    serde_json::to_string(value).map_err(|error| laravel::Error::msg(error.to_string()))
}

/// Whether the provider reported the usage of every turn, and there was one.
pub(crate) fn complete(usage: &Usage) -> bool {
    usage.turns_without_usage == 0 && usage.totals.turns > 0
}

/// The same tokens as far as the provider reported them: a turn whose usage is missing, such as one that just started,
/// adds nothing and hides nothing. A live card shows them; the report counts complete usage only.
pub(crate) fn reported_tokens(usage: &Usage) -> Option<u64> {
    let totals = &usage.totals;
    (totals.turns > 0).then(|| {
        totals.input_tokens
            + totals.output_tokens
            + totals.other_input_tokens
            + totals.other_output_tokens
    })
}

#[cfg(test)]
pub(super) mod fixture;
