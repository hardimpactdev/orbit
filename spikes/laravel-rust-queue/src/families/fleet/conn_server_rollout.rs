use serde::Deserialize;

use crate::families::{EngineHandler, receipt_plan};

pub(crate) const KIND: &str = "fleet.conn_server_rollout";
pub(crate) const PLAN: &str = "fleet.conn_server_rollout.r1";

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};

#[derive(Deserialize)]
struct Health {
    server: String,
    version: String,
}

pub(in crate::families) fn observed_version(stdout: &str) -> Option<String> {
    // The executor has already enforced direct HTTP 200 and its receipt body limit.
    // Decode the JSON here and persist only the version, without other health fields.
    let answer: serde_json::Value = serde_json::from_str(stdout).ok()?;
    let body = answer.get("body")?.as_str()?;
    if body.len() > 61_440 {
        return None;
    }
    let health: Health = serde_json::from_str(body).ok()?;
    (health.server == "conn-server" && !health.version.trim().is_empty()).then_some(health.version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn health_requires_identity_and_an_observed_version() {
        let version = |body: &str| observed_version(&json!({"body": body}).to_string());
        assert_eq!(
            version(r#"{"server":"conn-server","version":"0.6.1","other":"private"}"#),
            Some("0.6.1".into())
        );
        assert_eq!(version(r#"{"server":"other","version":"0.6.1"}"#), None);
        assert_eq!(version(r#"{"server":"conn-server","version":"  "}"#), None);
        assert_eq!(version(r#"{"server":"conn-server","version":1}"#), None);
        assert_eq!(
            version(r#"{"server":"conn-server","version":"1","version":"2"}"#),
            None
        );
    }
}
