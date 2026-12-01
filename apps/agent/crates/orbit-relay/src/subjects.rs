//! NATS stream, bucket, consumer and subject names.
use crate::ids::{NodeId, OperationId, TargetId};
/// NATS name `ORBIT`.
pub const ACCOUNT: &str = "ORBIT";
/// NATS name `ORDERS`.
pub const ORDERS: &str = "ORDERS";
/// NATS name `RECEIPTS`.
pub const RECEIPTS: &str = "RECEIPTS";
/// NATS name `ENGINE`.
pub const ENGINE: &str = "ENGINE";
/// NATS name `EVENTS`.
pub const EVENTS: &str = "EVENTS";
/// NATS name `TARGET_NOTICES`.
pub const TARGET_NOTICES: &str = "TARGET_NOTICES";
/// NATS name `CONTENT`.
pub const CONTENT: &str = "CONTENT";
/// NATS name `NODES`.
pub const NODES: &str = "NODES";
/// NATS name `orbit.node.*.orders`.
pub const ORDERS_FILTER: &str = "orbit.node.*.orders";
/// NATS name `orbit.receipts.*`.
pub const RECEIPTS_FILTER: &str = "orbit.receipts.*";
/// NATS name `orbit.engine.>`.
pub const ENGINE_FILTER: &str = "orbit.engine.>";
/// NATS name `orbit.events.>`.
pub const EVENTS_FILTER: &str = "orbit.events.>";
/// NATS name `orbit.target.*.>`.
pub const TARGET_NOTICES_FILTER: &str = "orbit.target.*.>";
/// NATS name `orbit.engine.start`.
pub const ENGINE_START: &str = "orbit.engine.start";
/// NATS name `orbit.engine.deadline`.
pub const ENGINE_DEADLINE: &str = "orbit.engine.deadline";
/// Builds the node orders.
pub fn node_orders(node: &NodeId) -> String {
    format!("orbit.node.{node}.orders")
}
/// Builds the node reads.
pub fn node_reads(node: &NodeId) -> String {
    format!("orbit.node.{node}.reads")
}
/// Builds the node consumer.
pub fn node_consumer(node: &NodeId) -> String {
    format!("node-{node}")
}
/// Builds the node inbox.
pub fn node_inbox(node: &NodeId) -> String {
    format!("_INBOX.{}", node_consumer(node))
}
/// Builds the node receipts.
pub fn node_receipts(node: &NodeId) -> String {
    format!("orbit.receipts.{node}")
}
/// Builds the node capabilities key.
pub fn node_capabilities_key(node: &NodeId) -> String {
    format!("n{node}")
}
/// Builds the node content key.
pub fn node_content_key(node: &NodeId, digest: &str) -> String {
    format!("n{node}.{digest}")
}
/// Builds the capabilities subject.
pub fn capabilities_subject(node: &NodeId) -> String {
    format!("$KV.{NODES}.{}", node_capabilities_key(node))
}
/// Builds the content get subject.
pub fn content_get_subject(node: &NodeId, digest: &str) -> String {
    format!(
        "$JS.API.DIRECT.GET.KV_{CONTENT}.$KV.{CONTENT}.{}",
        node_content_key(node, digest)
    )
}
/// Builds the engine schedule.
pub fn engine_schedule(operation: &OperationId, step: &str, sends: u32) -> String {
    format!("orbit.engine.schedule.{operation}.{step}.{sends}")
}
/// Builds the target revoked.
pub fn target_revoked(target: &TargetId) -> String {
    format!("orbit.target.{}.revoked", target_token(target))
}
/// Builds the target notices filter.
pub fn target_notices_filter(target: &TargetId) -> String {
    format!("orbit.target.{}.>", target_token(target))
}
// A target occupies one NATS token. Percent is outside the ID alphabet.
fn target_token(target: &TargetId) -> String {
    target.as_str().replace('.', "%2E")
}
/// Subject for a Gateway record broadcast.
pub fn event_subject(kind: crate::events::RecordEventType) -> String {
    format!("orbit.events.{}", kind.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::RecordEventType;

    #[test]
    fn executor_subjects_match_the_gateway() {
        let node = "7".parse().expect("node");
        assert_eq!(node_orders(&node), "orbit.node.7.orders");
        assert_eq!(node_reads(&node), "orbit.node.7.reads");
        assert_eq!(node_consumer(&node), "node-7");
        assert_eq!(node_inbox(&node), "_INBOX.node-7");
        assert_eq!(node_receipts(&node), "orbit.receipts.7");
        assert_eq!(capabilities_subject(&node), "$KV.NODES.n7");
        assert_eq!(
            content_get_subject(&node, "abc"),
            "$JS.API.DIRECT.GET.KV_CONTENT.$KV.CONTENT.n7.abc"
        );
        assert_eq!(
            engine_schedule(&"42".parse().expect("operation"), "wake", 2),
            "orbit.engine.schedule.42.wake.2"
        );
    }

    #[test]
    fn record_and_notice_subjects_match_their_stream_filters() {
        let target = "a.b".parse().expect("target");
        assert_eq!(target_revoked(&target), "orbit.target.a%2Eb.revoked");
        assert_eq!(target_notices_filter(&target), "orbit.target.a%2Eb.>");
        assert_eq!(
            event_subject(RecordEventType::DeployStepUpdated),
            "orbit.events.deploy_step.updated"
        );
    }
}
