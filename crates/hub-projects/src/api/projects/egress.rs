//! Hub settings use the same domain rules and write admission as Projects.

use super::{ApiError, ApiResult, Json, JsonRejection, StrictValue, data, db, json, rules};

pub(super) async fn show() -> ApiResult {
    Ok(data(
        json!({"egress_allow_domains": db::egress::hub().await?}),
    ))
}

pub(super) async fn update(body: Result<Json<StrictValue>, JsonRejection>) -> ApiResult {
    let Json(StrictValue(body)) = body?;
    let value = body
        .as_object()
        .filter(|fields| fields.len() == 1)
        .and_then(|fields| fields.get("egress_allow_domains"))
        .ok_or_else(|| ApiError::validation("body", "provide only egress_allow_domains"))?;
    let domains = rules::egress_allow_domains(value)?;
    crate::api::transaction(async move || {
        db::egress::replace(db::egress::Scope::Hub, &domains).await?;
        orbit_hub_core::egress::ensure_fits().await?;
        Ok(data(json!({"egress_allow_domains": domains})))
    })
    .await
}
