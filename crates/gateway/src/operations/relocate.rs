//! `node.role_relocate`: moves a role from one node to another with one active holder throughout. The target takes the
//! role first (`role.add`); for `websocket` it then applies the app registry, so Reverb serves every app there; only then
//! does the source give the role up (`role.remove`, without purge). A failure before the removal leaves the role active
//! on the source, so the role is never without a holder.
//!
//! Ported from Orbit's `AdmitNodeRoleOperationAction::relocate` and `NodeRoleRelocateInput` (admission in
//! `api::node_settings`); the steps are Omega's role actions, not Orbit's Swamp run.

use chrono::Utc;
use serde_json::{Value, json};

use super::{JobResult, apply_role, db_err, role_remove};
use crate::{AppState, db};

pub const KIND: &str = "node.role_relocate";

/// The roles a relocate moves.
pub const RELOCATABLE: &[&str] = &["gateway", "websocket"];

pub async fn job(state: AppState, role: String, from: String, to: String) -> JobResult {
    let target = apply_role(&state, &to, &role).await?;
    let registry = if role == "websocket" {
        crate::api::websockets::apply_on(state.clone(), to.clone())
            .await
            .map_err(|e| format!("websocket registry on {to}: {e}"))?
    } else {
        Value::Null
    };
    db::set_role(&from, &role, "removing", Utc::now())
        .await
        .map_err(db_err)?;
    let source = role_remove(state, from.clone(), role.clone(), false, "active".into()).await?;
    Ok(
        json!({"role": role, "from": from, "to": to, "target": target, "registry": registry, "source": source}),
    )
}
