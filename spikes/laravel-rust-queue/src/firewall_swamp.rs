//! Admission for the existing PHP start queue when the Node cannot execute a firewall order.
use laravel::axum::http::StatusCode;
use laravel::db::AnyTransaction;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::activity_http::{Answer, error};

#[derive(Clone, Deserialize)]
#[serde(untagged)]
pub enum SwampContext {
    Ready { workflow: String, ssh: Value },
    Refused { status: u16, error: Value },
}

pub fn plan(
    routed: bool,
    context: Option<&SwampContext>,
    node: i64,
    input: &mut Value,
) -> Result<Option<String>, Answer> {
    if routed {
        return Ok(None);
    }
    capture(context, node, input).map(Some)
}

/// Capture the private front door's trusted target, or return the same public error it observed.
fn capture(context: Option<&SwampContext>, node: i64, input: &mut Value) -> Result<String, Answer> {
    match context {
        Some(SwampContext::Ready { workflow, ssh })
            if !workflow.is_empty() && ssh["target"]["node_id"] == node =>
        {
            input["firewall"]["ssh"] = ssh.clone();
            Ok(workflow.clone())
        }
        Some(SwampContext::Refused {
            status,
            error: reason,
        }) => Err((
            StatusCode::from_u16(*status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE),
            json!({"error":reason}),
            None,
        )),
        _ => Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "spike.swamp_fallback_unavailable",
            "The Gateway could not prepare the native firewall workflow.",
            json!({}),
        )),
    }
}

pub async fn start(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    node: i64,
    workflow: Option<&str>,
) -> laravel::Result<()> {
    let Some(workflow) = workflow else {
        return crate::engine::record_start(tx, id, node).await;
    };
    let state = json!({"swamp_start":{"workflow": workflow, "key":format!("operation:{id}"), "owner":"swamp"}});
    tx.query("update operations set state = ? where id = ?")
        .bind(state.to_string())
        .bind(id)
        .statement()
        .await?;
    tx.query("insert into rust_firewall_starts (operation_id) values (?)")
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_capture_for_the_admitted_target_can_supply_ssh() {
        let mut input = json!({"firewall":{"ensure":"present"}});
        let context = SwampContext::Ready {
            workflow: "operation-firewall-direct".into(),
            ssh: json!({"target":{"node_id":2}}),
        };
        assert!(capture(None, 2, &mut input).is_err());
        assert!(capture(Some(&context), 1, &mut input).is_err());
        assert!(input["firewall"]["ssh"].is_null());
        assert_eq!(
            capture(Some(&context), 2, &mut input).unwrap(),
            "operation-firewall-direct"
        );
        assert_eq!(input["firewall"]["ssh"]["target"]["node_id"], 2);
    }
}
