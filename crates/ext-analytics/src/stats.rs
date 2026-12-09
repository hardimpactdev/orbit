use axum::{
    Json,
    extract::{Path, Query, rejection::QueryRejection},
    http::header,
};
use laravel::container::Inject;
use orbit_extension::{Host, HostResult, Refusal};
use serde::{Deserialize, Serialize};

use crate::{
    plausible::{
        Plausible,
        stats::{Period, ReadError, Stats},
    },
    stack, store, tracking,
};

#[derive(Deserialize)]
pub(super) struct StatsQuery {
    period: Option<Period>,
}

#[derive(Serialize)]
pub(super) struct StatsResponse {
    data: Report,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Report {
    Unavailable {
        available: bool,
    },
    Available {
        available: bool,
        driver: &'static str,
        site_domain: String,
        #[serde(flatten)]
        read: Read,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
enum Read {
    Metrics {
        readable: bool,
        #[serde(flatten)]
        stats: Stats,
    },
    Error {
        readable: bool,
        error_code: &'static str,
        error: &'static str,
    },
}

impl From<ReadError> for Read {
    fn from(error: ReadError) -> Self {
        Self::Error {
            readable: false,
            error_code: error.code,
            error: error.message,
        }
    }
}

pub(super) async fn show(
    host: Inject<dyn Host>,
    Path(id): Path<i64>,
    query: Result<Query<StatsQuery>, QueryRejection>,
) -> HostResult<([(header::HeaderName, &'static str); 1], Json<StatsResponse>)> {
    let Query(query) = query
        .map_err(|_| Refusal::new(422, "validation.failed", "Use day, 7d, or 30d for period."))?;
    let data = report(&*host, id, query.period).await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(StatsResponse { data }),
    ))
}

async fn report(host: &dyn Host, id: i64, period: Option<Period>) -> HostResult<Report> {
    tracking::instance(host, id).await?;
    let db = host.database()?;
    let unavailable = Report::Unavailable { available: false };
    let Some(binding) = store::tracking(&db, id).await? else {
        return Ok(unavailable);
    };
    if !host
        .route(&binding.host)
        .await?
        .is_some_and(|route| tracking::enabled(&binding, &route))
    {
        return Ok(unavailable);
    }
    let Some(placement) = store::stack(&db).await? else {
        return Ok(unavailable);
    };
    if stack::route(host, &placement)
        .await?
        .is_none_or(|route| route.status != "active")
    {
        return Ok(unavailable);
    }
    let result = if let Some(key) = store::api_key(&db).await? {
        match Plausible::connect(host, &placement, key).await {
            Ok(plausible) => plausible.stats(&binding.domain, period).await,
            Err(_) => Err(ReadError::UNREACHABLE),
        }
    } else {
        Err(ReadError {
            code: "analytics.stats_key_missing",
            message: "Store a Plausible Stats API key with analytics:credentials:set.",
        })
    };
    let read = match result {
        Ok(stats) => Read::Metrics {
            readable: true,
            stats,
        },
        Err(error) => error.into(),
    };
    Ok(Report::Available {
        available: true,
        driver: "plausible_ce",
        site_domain: binding.domain,
        read,
    })
}
