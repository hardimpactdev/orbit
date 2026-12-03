use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use curve25519_dalek::montgomery::MontgomeryPoint;
use serde_json::Value;
use sha2::{Digest, Sha256};

const INSPECT: &str = "conn.launch_inspect";
const DISPATCH: &str = "conn.launch_dispatch";
const ACTIONS: &[&str] = &[
    "conn.guest_project.inspect",
    "conn.guest_thread.send",
    "conn.guest_thread.read",
];

pub(super) async fn socket(node: i64, private_request: &str) -> Option<String> {
    let socket = std::env::var("ORBIT_RUST_CONN_OPERATIONS_SOCKET").ok()?;
    if !socket.starts_with('/') || private_request.len() > 1024 {
        return None;
    }
    let enabled = std::env::var("ORBIT_RUST_RECEIPT_PLANS").ok()?;
    if ![INSPECT, DISPATCH]
        .into_iter()
        .all(|kind| enabled.split(',').any(|entry| entry == kind))
    {
        return None;
    }
    let configured = std::env::var("ORBIT_CONN_LAUNCH_RECIPIENTS").ok()?;
    let recipients = serde_json::from_str::<Value>(&configured).ok()?;
    let feature = recipient_feature(recipients[node.to_string()].as_str()?)?;

    let (inspect, dispatch, report) = tokio::join!(
        crate::engine_worker::supports_local_plan("conn.launch_inspect.r1"),
        crate::engine_worker::supports_local_plan("conn.launch_dispatch.r1"),
        tokio::time::timeout(Duration::from_secs(2), crate::engine::node_report(node)),
    );
    let report = report.ok()?.ok()?;
    (inspect && dispatch && supports(&report, &feature)).then_some(socket)
}

fn recipient_feature(encoded: &str) -> Option<String> {
    let key: [u8; 32] = STANDARD.decode(encoded).ok()?.try_into().ok()?;
    if MontgomeryPoint(key).mul_clamped([0xf0; 32]).to_bytes() == [0; 32] {
        return None;
    }
    Some(format!(
        "conn.guest_thread.recipient.{}",
        hex::encode(Sha256::digest(key))
    ))
}

fn supports(report: &Value, feature: &str) -> bool {
    let contains = |field: &str, expected: &str| {
        report[field]
            .as_array()
            .is_some_and(|entries| entries.iter().any(|entry| entry.as_str() == Some(expected)))
    };
    ACTIONS
        .iter()
        .all(|action| contains("actions", action) && contains("node_targets", action))
        && contains("features", feature)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn settlement_requires_node_targets_and_the_enrolled_recipient() {
        let mut key = [0; 32];
        assert!(recipient_feature(&STANDARD.encode(key)).is_none());
        key[0] = 9;
        let feature = recipient_feature(&STANDARD.encode(key)).unwrap();
        let mut report =
            json!({"actions": ACTIONS, "node_targets": ACTIONS, "features": [&feature]});
        assert!(supports(&report, &feature));
        assert!(!supports(&report, "conn.guest_thread.recipient.different"));
        report["node_targets"] = json!(["conn.guest_project.inspect", "conn.guest_thread.send"]);
        assert!(!supports(&report, &feature));
    }
}
