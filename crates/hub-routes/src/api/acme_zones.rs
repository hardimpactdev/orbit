//! The public DNS zones in which the Hub proves the names of private Routes, each with a token for that one zone.

use axum::{
    extract::Path,
    http::StatusCode,
    response::{IntoResponse as _, Response},
};
use chrono::Utc;
use laravel::container::Inject;
use orbit_hub_core::acme::cloudflare::{self, Refused};
use orbit_hub_core::db::certificates::{self, Zone};
use serde_json::{Value, json};

use super::{Api, ApiError, ApiResult, SecretJson, data, transaction};
use crate::{AppState, db, validation::domain::normalize_domain};

const ZONE: &str = "/acme/zones/{zone}";

pub fn routes(route: &mut Api<'_>) {
    route.get("acme:zone:list", "/acme/zones", list);
    route.put("acme:zone:set", ZONE, set);
    // Its body has the token, which a transcript of an MCP client would keep.
    route.http_only("acme:zone:set");
    route.delete("acme:zone:remove", ZONE, remove);
}

fn view(zone: &Zone) -> Value {
    json!({"zone": zone.zone, "provider": zone.provider, "updated_at": zone.updated_at})
}

fn zone_name(zone: &str) -> ApiResult<String> {
    normalize_domain(zone)
        .ok_or_else(|| ApiError::validation("zone", "zone must be a domain such as example.com"))
}

async fn list() -> ApiResult {
    let zones = certificates::zones().await?;
    Ok(data(zones.iter().map(view).collect::<Vec<_>>()))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetBody {
    provider: String,
    token: String,
}

async fn set(
    state: Inject<AppState>,
    Path(zone): Path<String>,
    SecretJson(body): SecretJson<SetBody>,
) -> ApiResult {
    let zone = zone_name(&zone)?;
    if body.provider != "cloudflare" {
        return Err(ApiError::validation(
            "provider",
            "provider must be cloudflare",
        ));
    }
    let token = body.token;
    if token.is_empty() || token.len() > 4096 || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(ApiError::validation(
            "token",
            "token must be 1 to 4096 printable characters without spaces",
        ));
    }
    let zone_id = cloudflare::only_zone(&state.acme.cloudflare, &token, &zone)
        .await
        .map_err(|refused| match refused {
            Refused::Scope => ApiError::conflict(
                "acme.token_scope",
                format!(
                    "The token has to reach the zone {zone} and no other. Give it Zone Read and DNS Edit for that zone alone."
                ),
            ),
            Refused::Provider(why) => {
                ApiError::new(StatusCode::BAD_GATEWAY, "acme.provider_failed", why)
            }
        })?;
    let stored = Zone {
        zone,
        provider: body.provider,
        zone_id,
        token: db::encrypt(token).await?,
        updated_at: Utc::now(),
    };
    certificates::put_zone(&stored).await?;
    Ok(data(view(&stored)))
}

async fn remove(Path(zone): Path<String>) -> ApiResult<Response> {
    let zone = zone_name(&zone)?;
    transaction(async || {
        for stored in certificates::enabled().await? {
            let Some(public) = &stored.public else {
                continue;
            };
            let proves = certificates::zone_of(&public.hostname).await?;
            if proves.is_some_and(|proves| proves.zone == zone) {
                return Err(ApiError::conflict(
                    "acme.zone_in_use",
                    format!(
                        "Route {} renews its public certificate in this zone.",
                        stored.route_id
                    ),
                ));
            }
        }
        if certificates::remove_zone(&zone).await? {
            Ok(())
        } else {
            Err(ApiError::not_found(format!("zone {zone} not found")))
        }
    })
    .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
