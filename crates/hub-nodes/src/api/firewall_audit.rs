//! `firewall:audit`: who reached what on one node over WireGuard, and what else lets machines in.
//!
//! `GET /nodes/{node}/firewall-audit` asks the node's agent (`firewall.audit`) and passes on its answer. The Hub stores
//! nothing. A node that cannot be read answers `200` with `status: "unverifiable"`, why, and no audit, as
//! `firewall-rule:list` does with `live=true`.

use axum::{Json, extract::Path, http::StatusCode};
use laravel::container::Inject;
use serde_json::{Value, json};

use super::{ApiError, ApiResult, data, nodes::find_node};
use crate::{AppState, operations::firewall as jobs};

pub fn routes(route: &mut super::Api<'_>) {
    route.get("firewall:audit", "/nodes/{node}/firewall-audit", audit);
}

async fn audit(state: Inject<AppState>, Path(node): Path<String>) -> ApiResult<Json<Value>> {
    let n = find_node(&node).await?;
    let read = if n.platform == "linux" {
        jobs::audit(&state, &n.name)
            .await
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))?
    } else {
        Err("firewall_rule.platform_unsupported".into())
    };
    let (status, error_code, audit) = match read {
        Ok(audit) => ("ok", None, Some(audit)),
        Err(code) => ("unverifiable", Some(code), None),
    };
    Ok(data(json!({
        "node": n.name,
        "agent": state.presence.of(&n).agent_json(),
        "status": status,
        "error_code": error_code,
        "audit": audit,
    })))
}

#[cfg(test)]
#[path = "firewall_audit_tests.rs"]
mod tests;
