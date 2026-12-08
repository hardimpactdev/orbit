//! Node presence and node state live in two JetStream KV buckets the Gateway makes, one key per node:
//!
//! - [`presence_bucket`] `<prefix>_presence`: the agent's [`crate::Heartbeat`], put every
//!   [`crate::HEARTBEAT_INTERVAL_SECS`]. Its max age is [`PRESENCE_MAX_AGE_SECS`], so a node's key is gone 15 s after
//!   its last put, and the node is offline.
//! - [`node_state_bucket`] `<prefix>_node_state`: the observer's [`crate::state::NodeState`]. Its max age is
//!   [`NODE_STATE_MAX_AGE_SECS`], so the bucket holds only states the Gateway trusts.
//!
//! A node may only publish a raw KV put on its own key subject ([`presence_subject`], [`node_state_subject`]). It has
//! no JetStream API, so it never reads a bucket: the server sends a read's answer to whatever reply subject a request
//! names.

use crate::state::STATE_FRESH_SECS;

/// How long a presence put counts: a node is online while its key is in the bucket.
pub const PRESENCE_MAX_AGE_SECS: u64 = 15;

/// How long a node state counts.
pub const NODE_STATE_MAX_AGE_SECS: u64 = STATE_FRESH_SECS.unsigned_abs();

/// `<prefix>_presence`.
pub fn presence_bucket(prefix: &str) -> String {
    format!("{prefix}_presence")
}

/// `<prefix>_node_state`.
pub fn node_state_bucket(prefix: &str) -> String {
    format!("{prefix}_node_state")
}

/// `$KV.<bucket>.<key>`: the subject a raw put of `key` in `bucket` goes to.
pub fn key_subject(bucket: &str, key: &str) -> String {
    format!("$KV.{bucket}.{key}")
}

/// `$KV.<prefix>_presence.<node>`: where node `node` puts its heartbeat.
pub fn presence_subject(prefix: &str, node: &str) -> String {
    key_subject(&presence_bucket(prefix), node)
}

/// `$KV.<prefix>_node_state.<node>`: where node `node` puts its state.
pub fn node_state_subject(prefix: &str, node: &str) -> String {
    key_subject(&node_state_bucket(prefix), node)
}

/// Puts `value` on the key subject `subject` as a raw JetStream publish, and waits until the stream stored it. The
/// node publishes only; it reads nothing back but the stream's acknowledgement on its own inbox.
pub async fn put(
    js: &async_nats::jetstream::Context,
    subject: String,
    value: Vec<u8>,
) -> Result<(), String> {
    js.publish(subject, value.into())
        .await
        .map_err(|e| e.to_string())?
        .await
        .map(drop)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subjects_name_one_key_in_the_prefix_bucket() {
        assert_eq!(presence_bucket("omega"), "omega_presence");
        assert_eq!(node_state_bucket("omega"), "omega_node_state");
        assert_eq!(presence_subject("omega", "a"), "$KV.omega_presence.a");
        assert_eq!(node_state_subject("omega", "a"), "$KV.omega_node_state.a");
    }
}
