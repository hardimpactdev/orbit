//! Effective-dated USD list prices for sidecar usage.

use axum::{
    Json,
    extract::{
        Query,
        rejection::{JsonRejection, QueryRejection},
    },
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, SecondsFormat, Utc};
use laravel::db::Row;
use orbit_extension::{HostResult, Refusal};
use orbit_proto::conn::{CostSource, Usage};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{data, database_error, store::sql, validation};

#[derive(Debug, Deserialize, Serialize)]
struct Rates {
    input: f64,
    cached_input: f64,
    cache_creation: f64,
    output: f64,
}

impl Rates {
    fn from_row(row: &Row, start: usize) -> laravel::Result<Self> {
        Ok(Self {
            input: row.try_get(start)?,
            cached_input: row.try_get(start + 1)?,
            cache_creation: row.try_get(start + 2)?,
            output: row.try_get(start + 3)?,
        })
    }
}

#[derive(Debug, Serialize)]
struct Price {
    id: i64,
    model: String,
    effective_from: String,
    #[serde(flatten)]
    rates: Rates,
    source_url: Option<String>,
    created_at: String,
}

impl Price {
    fn from_row(row: &Row) -> laravel::Result<Self> {
        Ok(Self {
            id: row.try_get(0)?,
            model: row.try_get(1)?,
            effective_from: row.try_get(2)?,
            rates: Rates::from_row(row, 3)?,
            source_url: row.try_get(7)?,
            created_at: row.try_get(8)?,
        })
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct Filter {
    model: Option<String>,
}

pub(crate) async fn list(query: Result<Query<Filter>, QueryRejection>) -> HostResult<Json<Value>> {
    let Query(filter) = query.map_err(|error| validation(error.body_text()))?;
    let prices = sql("SELECT id, model, effective_from, input, cached_input, cache_creation, output, source_url, created_at
                      FROM model_prices WHERE (?1 IS NULL OR model = ?1) ORDER BY model, effective_from DESC")?
        .bind(filter.model.filter(|model| !model.is_empty()))
        .select()
        .await
        .map_err(database_error)?
        .iter()
        .map(Price::from_row)
        .collect::<Result<Vec<_>, _>>()
        .map_err(database_error)?;
    Ok(data(json!(prices)))
}

#[derive(Debug, Deserialize)]
pub(crate) struct NewPrice {
    model: String,
    effective_from: DateTime<Utc>,
    #[serde(flatten)]
    rates: Rates,
    source_url: Option<String>,
}

pub(crate) async fn create(body: Result<Json<NewPrice>, JsonRejection>) -> HostResult<Response> {
    let Json(price) = body.map_err(|error| validation(error.body_text()))?;
    let model = price.model.trim();
    if model.is_empty() || model.chars().count() > 255 {
        return Err(validation("model must contain 1 to 255 characters"));
    }
    let Rates {
        input,
        cached_input,
        cache_creation,
        output,
    } = price.rates;
    if [input, cached_input, cache_creation, output]
        .into_iter()
        .any(|rate| !rate.is_finite() || rate < 0.0)
    {
        return Err(validation(
            "Rates must be finite non-negative USD amounts per million tokens",
        ));
    }
    let source_url = price
        .source_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty());
    if source_url.is_some_and(|url| {
        url.len() > 2048
            || !url::Url::parse(url)
                .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some())
    }) {
        return Err(validation(
            "source_url must be an HTTP or HTTPS URL of at most 2048 bytes",
        ));
    }
    // Keep every effective date in the same precision and zone for SQLite ordering.
    let effective_from = timestamp(price.effective_from);
    if effective_from.len() != 30 {
        return Err(validation(
            "effective_from must be a four-digit calendar year with an explicit UTC offset",
        ));
    }
    let row = sql("INSERT INTO model_prices (model, effective_from, input, cached_input, cache_creation, output, source_url, created_at)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                   ON CONFLICT (model, effective_from) DO NOTHING
                   RETURNING id, model, effective_from, input, cached_input, cache_creation, output, source_url, created_at")?
        .bind(model)
        .bind(effective_from)
        .bind(input)
        .bind(cached_input)
        .bind(cache_creation)
        .bind(output)
        .bind(source_url)
        .bind(timestamp(Utc::now()))
        .select_one()
        .await
        .map_err(database_error)?
        .ok_or_else(|| Refusal::conflict("model_price.exists", "This model already has a price at that effective date."))?;
    let price = Price::from_row(&row).map_err(database_error)?;
    Ok((StatusCode::CREATED, data(json!(price))).into_response())
}

fn timestamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "USD estimates use f64 and token counts up to 2^53 convert exactly"
)]
fn millions(tokens: u64) -> f64 {
    (tokens as f64) / 1e6
}

pub(crate) async fn estimate_missing(
    usage: &mut Usage,
    pulled_at: DateTime<Utc>,
) -> HostResult<()> {
    if usage.cost_usd.is_some() || usage.models.is_empty() {
        return Ok(());
    }
    let effective_at = timestamp(pulled_at);
    let mut total = 0.0;
    for row in &usage.models {
        let tokens = &row.tokens;
        let Some(uncached) = tokens
            .input_tokens
            .checked_sub(tokens.cached_input_tokens)
            .and_then(|input| input.checked_sub(tokens.cache_creation_tokens))
        else {
            return Ok(());
        };
        if tokens.input_tokens == 0 && tokens.output_tokens == 0 {
            continue;
        }
        let rate = sql("SELECT input, cached_input, cache_creation, output FROM model_prices
                        WHERE model = ?1 AND effective_from <= ?2 ORDER BY effective_from DESC LIMIT 1")?
            .bind(&row.model)
            .bind(&effective_at)
            .select_one()
            .await
            .map_err(database_error)?;
        let Some(rate) = rate else {
            return Ok(());
        };
        let rate = Rates::from_row(&rate, 0).map_err(database_error)?;
        // Conn includes cached tokens in input and reasoning tokens in output.
        // Separately reported other usage has no cache split or model attribution.
        total += millions(uncached) * rate.input
            + millions(tokens.cached_input_tokens) * rate.cached_input
            + millions(tokens.cache_creation_tokens) * rate.cache_creation
            + millions(tokens.output_tokens) * rate.output;
    }
    if total.is_finite() {
        usage.cost_usd = Some(total);
        usage.cost_source = CostSource::Estimated;
    }
    Ok(())
}
