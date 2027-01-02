//! What one resource, or all that a caller has access to, counted in a period, for the Dashboard.
//!
//! The Hub decides who may ask and what that reaches, and the node that Metrics is placed on answers: it owns the queries and all of
//! the arithmetic ([`orbit_extension::dashboard`]). Nothing is stored, so a question can be asked again at any time.
//!
//! The Hub's Dashboard read asks about all that its caller reaches, which it resolved for its other sources too ([`Source`]). So do
//! its reads of the requests to Routes, of what ran, of the database servers and of Processes.

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use orbit_extension::{
    Caller, Host, HostResult, NodeFacts, Refusal,
    dashboard::{Period, Query, Reply, Scope, databases, processes, routes, runs},
    insights::{Gap, MetricsSource},
    task_insights::MetricsNode,
};
use serde::Deserialize;

use crate::{SLUG, store};

/// A question as it arrives, before anything of it is known to be right.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ask {
    /// The resource, or all that the caller has access to. A question without either is refused.
    pub scope: Option<Scope>,
    /// Where the period ends. Not in the future.
    pub end: DateTime<Utc>,
    /// `24h`, `7d` or `30d`.
    pub period: String,
}

fn invalid(message: &str) -> Refusal {
    Refusal::new(422, "validation.failed", message)
}

/// Answers `ask` for `caller`, who needs access to the resource. When the node does not answer in time or not in full, the
/// answer has a gap for each bucket that says so.
///
/// # Errors
/// `validation.failed` for a question that is not one, `metrics.scope_required` for a resource that the caller has no access
/// to or that does not exist, `metrics.assignment_missing` without a placement, and `metrics.node_unavailable` when the node of
/// the placement is gone or no longer has a role that Metrics runs on. The node is asked in none of these cases.
pub async fn query(host: &dyn Host, caller: &Caller, ask: Ask) -> HostResult<Reply> {
    let scope = ask
        .scope
        .ok_or_else(|| invalid("Name the Project or the node."))?;
    let period = Period::parse(&ask.period)
        .ok_or_else(|| invalid("The period is one of 24h, 7d and 30d."))?;
    if !(DateTime::UNIX_EPOCH..=Utc::now()).contains(&ask.end) {
        return Err(invalid("The end is a time in the past."));
    }
    let access = host.dashboard_access(caller, scope).await?.ok_or_else(|| {
        Refusal::new(
            403,
            "metrics.scope_required",
            "Access to this Project or node is required.",
        )
    })?;
    let query = Query {
        scope,
        epoch: access.epoch,
        reach: access.reach,
        end: ask.end,
        period,
    };
    answer(host, &query).await
}

const ASSIGNMENT_MISSING: &str = "metrics.assignment_missing";

/// The answer of the node that Metrics is placed on to `query`, whose reach the Hub resolved.
async fn answer(host: &dyn Host, query: &Query) -> HostResult<Reply> {
    let node = placed(host).await??;
    host.metrics_dashboard(&node.id, query).await
}

/// Metrics' part of the Dashboard read.
pub(super) struct Source;

impl MetricsSource for Source {
    fn answer<'a>(
        &'a self,
        host: &'a dyn Host,
        query: &'a Query,
    ) -> BoxFuture<'a, Result<Reply, Gap>> {
        Box::pin(asked(host, answer(host, query)))
    }

    fn routes<'a>(
        &'a self,
        host: &'a dyn Host,
        query: &'a routes::Query,
    ) -> BoxFuture<'a, Result<routes::Reply, Gap>> {
        Box::pin(asked(host, async move {
            let node = placed(host).await??;
            host.metrics_routes(&node.id, query).await
        }))
    }

    fn runs<'a>(
        &'a self,
        host: &'a dyn Host,
        query: &'a runs::Query,
    ) -> BoxFuture<'a, Result<runs::Reply, Gap>> {
        Box::pin(asked(host, async move {
            let node = placed(host).await??;
            host.metrics_runs(&node.id, query).await
        }))
    }

    fn databases<'a>(
        &'a self,
        host: &'a dyn Host,
        query: &'a databases::Query,
    ) -> BoxFuture<'a, Result<databases::Reply, Gap>> {
        Box::pin(asked(host, async move {
            let node = placed(host).await??;
            host.metrics_databases(&node.id, query).await
        }))
    }

    fn processes<'a>(
        &'a self,
        host: &'a dyn Host,
        query: &'a processes::Query,
    ) -> BoxFuture<'a, Result<processes::Reply, Gap>> {
        Box::pin(asked(host, async move {
            let node = placed(host).await??;
            host.metrics_processes(&node.id, query).await
        }))
    }
}

/// What `answer` finds while Metrics is on, or why nobody can be asked.
async fn asked<T>(
    host: &dyn Host,
    answer: impl Future<Output = HostResult<T>> + Send,
) -> Result<T, Gap> {
    let enabled = host.extension_enabled(SLUG).await;
    if !enabled.map_err(|_| Gap::Unavailable)? {
        return Err(Gap::Disabled);
    }
    answer.await.map_err(|refusal| match refusal.code {
        ASSIGNMENT_MISSING => Gap::NotConfigured,
        _ => Gap::Unavailable,
    })
}

/// The node that Metrics runs on, or why there is none now: `metrics.assignment_missing` or `metrics.node_unavailable`.
async fn placed(host: &dyn Host) -> HostResult<Result<NodeFacts, Refusal>> {
    let Some(placement) = store::stack(&host.database()?).await? else {
        return Ok(Err(Refusal::conflict(
            ASSIGNMENT_MISSING,
            "Deploy Metrics to use it.",
        )));
    };
    // The name leads to the node only while it is the one that was chosen.
    let node = host.node(&placement.node).await?.filter(|node| {
        node.id == placement.node_id && node.platform == "linux" && node.serves_routes
    });
    Ok(node.ok_or_else(|| {
        Refusal::conflict(
            "metrics.node_unavailable",
            "The node that Metrics was deployed on is gone or has no active Caddy role.",
        )
    }))
}

/// Tells Tasks which node computes its report.
pub(super) struct Placement;

impl MetricsNode for Placement {
    fn find<'a>(&'a self, host: &'a dyn Host) -> BoxFuture<'a, HostResult<Option<String>>> {
        Box::pin(async move {
            if !host.extension_enabled(SLUG).await? {
                return Ok(None);
            }
            Ok(placed(host).await?.ok().map(|node| node.id))
        })
    }
}
