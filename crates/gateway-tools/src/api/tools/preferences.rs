use axum::extract::{Query, rejection::QueryRejection};
use serde::Deserialize;

use super::{ApiError, ApiResult, check_node_eligible, data, require_node};
use crate::{
    api::SecretJson,
    db::tool_preferences::{self as prefs, Preferences},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    node: Option<String>,
    platform: Option<String>,
}

type Selector = Result<Query<Scope>, QueryRejection>;

async fn resolve(query: Selector) -> ApiResult<(String, Option<String>)> {
    let Query(scope) =
        query.map_err(|_| ApiError::validation("query", "invalid preference scope"))?;
    match (scope.platform, scope.node) {
        (Some(platform), None) if prefs::defaults(&platform).is_some() => Ok((platform, None)),
        (None, Some(name)) if !name.trim().is_empty() => {
            let node = require_node(&name).await?;
            check_node_eligible(&node)?;
            Ok((node.platform, Some(name)))
        }
        _ => Err(ApiError::validation(
            "query",
            "supply either platform (macos or linux) or node",
        )),
    }
}

pub(super) async fn get(query: Selector) -> ApiResult {
    let (platform, node) = resolve(query).await?;
    Ok(data(prefs::get(&platform, node.as_deref()).await?))
}

pub(super) async fn put(query: Selector, SecretJson(input): SecretJson<Preferences>) -> ApiResult {
    let (platform, node) = resolve(query).await?;
    let allowed = prefs::defaults(&platform).unwrap_or_default();
    for (field, names) in [("priority", &input.priority), ("muted", &input.muted)] {
        for (i, name) in names.iter().enumerate() {
            if !allowed.contains(&name.as_str()) || names[..i].contains(name) {
                return Err(ApiError::validation(
                    field,
                    "use distinct managers supported on this platform",
                ));
            }
        }
    }
    prefs::put(&platform, node.as_deref(), &input).await?;
    Ok(data(prefs::get(&platform, node.as_deref()).await?))
}

pub(super) async fn reset(query: Selector) -> ApiResult {
    let (platform, node) = resolve(query).await?;
    prefs::reset(&platform, node.as_deref()).await?;
    Ok(data(prefs::get(&platform, node.as_deref()).await?))
}
