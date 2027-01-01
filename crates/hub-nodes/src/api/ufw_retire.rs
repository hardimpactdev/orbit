//! `node:ufw:retire`: Orbit's own firewall decides on a shared host in place of `ufw`.
//!
//! `POST /nodes/{node}/ufw/retire` with an optional `{ufw_rules_sha256}` starts `firewall.ufw_retire`, or says why the node keeps `ufw`
//! ([`crate::firewall::snapshot::switch::retire`]). When `ufw` has rules that Orbit did not create, the refusal lists them with their
//! digest. Sending that digest back accepts that they stop applying.

use axum::{body::Bytes, extract::Path, response::Response};
use laravel::container::Inject;
use orbit_proto::firewall::Digest;
use serde_json::{Map, Value};

use super::firewall_access::{find, started};
use super::{ApiError, ApiResult};
use crate::AppState;
use crate::firewall::snapshot::switch::retire;

const FIELD: &str = "ufw_rules_sha256";

pub fn routes(route: &mut super::Api<'_>) {
    route.post("node:ufw:retire", "/nodes/{node}/ufw/retire", start);
}

/// The digest that somebody accepts. No body and `null` accept nothing.
fn accepted(body: &[u8]) -> ApiResult<Option<Digest>> {
    if body.is_empty() {
        return Ok(None);
    }
    let map: Map<String, Value> = match serde_json::from_slice(body) {
        Ok(Value::Object(map)) => map,
        Ok(_) => return Err(ApiError::validation("body", "must be a JSON object")),
        Err(e) => return Err(ApiError::validation("body", e.to_string())),
    };
    if let Some(key) = map.keys().find(|key| *key != FIELD) {
        let why = "unknown field; the only field is ufw_rules_sha256";
        return Err(ApiError::validation(key, why));
    }
    match map.get(FIELD) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let digest = value.as_str().and_then(|text| text.parse().ok());
            digest.map(Some).ok_or_else(|| {
                ApiError::validation(
                    FIELD,
                    "The ufw_rules_sha256 field must be 64 lowercase hex digits.",
                )
            })
        }
    }
}

async fn start(
    state: Inject<AppState>,
    Path(node): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let n = find(&node).await?;
    let accepted = accepted(&body)?;
    started(retire::start(&state, &n, accepted).await)
}

#[cfg(test)]
#[path = "ufw_retire_tests.rs"]
mod tests;
