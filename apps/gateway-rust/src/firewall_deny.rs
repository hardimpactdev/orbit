//! `POST /api/v1/nodes/{node}/firewall-rules/deny` (route `firewall:deny`, MCP tool `firewall-deny`), the approved chart
//! docs/cli/firewall/deny.mmd. It reproduces PHP's FirewallRulesController::deny and StoreFirewallRuleAction, in PHP's order:
//!
//! 1. The shared prelude (crate::firewall::prelude): the peer, the `{node}` binding, node access, the Idempotency-Key and its
//!    replay, with the route default `firewall_action: deny` in the fingerprint.
//! 2. StoreFirewallRuleRequest (crate::firewall::validated), shared with allow.
//! 3. crate::firewall::store_rule in one transaction: the Linux check (422 `firewall.platform_unsupported`), then this
//!    module's FirewallProtectedPorts::guard (422 `firewall.protected_port`), so the guard answers before the rule identity
//!    and the Node's lock (`operation.target_busy`); then the rule saved as `provisioning` with its intent, the queued
//!    Operation under `node_firewall:<id>` and the bound run with step `ensure-0`. After the commit the start event goes out
//!    before the 202 (crate::firewall::started).
//!
//! The protected catalog and the intent use the same database transaction.

use std::net::SocketAddr;

use laravel::axum::extract::{ConnectInfo, Path, Request};
use laravel::axum::http::StatusCode;
use laravel::axum::response::Response;
use serde_json::Value;

use crate::firewall::{self, Admission, Kind};

pub(crate) async fn deny(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(node): Path<String>,
    request: Request,
) -> Response {
    firewall::http(Kind::Deny, peer, node, request).await
}

/// HTTP and MCP share this admission path (crate::firewall::admitted_as). A new run publishes its start after the database
/// commit.
pub(crate) async fn admitted(
    peer: SocketAddr,
    node: &str,
    content: &[u8],
    key: Admission,
    request_id: &str,
) -> (StatusCode, Value) {
    firewall::admitted_as(Kind::Deny, peer, node, content, key, request_id).await
}

/// A port or an ordered range as its bounds; `None` when it does not parse.
fn bounds(port: &str) -> Option<(u32, u32)> {
    let (start, end) = port.split_once(':').unwrap_or((port, port));
    Some((start.parse().ok()?, end.parse().ok()?))
}

/// FirewallProtectedPorts::overlaps: two ports or ranges share at least one port. A side that does not parse counts as
/// overlapping, so a malformed protected entry refuses the deny instead of turning the guard off.
fn overlaps(left: &str, right: &str) -> bool {
    match (bounds(left), bounds(right)) {
        (Some(a), Some(b)) => a.0 <= b.1 && b.0 <= a.1,
        _ => true,
    }
}

/// FirewallProtectedPorts::guard: the first protected port (unique, in entry order) the denied port or range overlaps,
/// whatever the deny's source and protocol.
pub(super) fn guard<'a>(ports: impl IntoIterator<Item = &'a str>, port: &str) -> Option<&'a str> {
    ports
        .into_iter()
        .find(|protected| overlaps(protected, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guard_refuses_any_overlap_with_a_protected_port() {
        let protected = ["22", "2222", "51820"];
        assert_eq!(guard(protected, "22"), Some("22"));
        assert_eq!(guard(protected, "20:30"), Some("22"));
        assert_eq!(guard(protected, "2000:3000"), Some("2222"));
        assert_eq!(guard(protected, "51820"), Some("51820"));
        assert_eq!(guard(protected, "1:65535"), Some("22"));
        assert_eq!(guard(protected, "23"), None);
        assert_eq!(guard(protected, "8443"), None);
        // A public SSH port of 22 repeats an entry; the first overlapping entry still wins.
        assert_eq!(guard(["22", "22", "51820"], "51819:51821"), Some("51820"));
    }

    #[test]
    fn overlaps_matches_php() {
        assert!(
            overlaps("22", "22")
                && overlaps("20:30", "22")
                && overlaps("22", "20:30")
                && overlaps("30:40", "40:50")
        );
        assert!(!overlaps("21", "22") && !overlaps("23:30", "22") && !overlaps("10:20", "21:30"));
    }

    #[test]
    fn a_protected_entry_that_does_not_parse_still_refuses() {
        assert!(overlaps("", "8443") && overlaps("ssh", "8443") && overlaps("22:", "8443"));
        assert_eq!(guard(["not-a-port"], "8443"), Some("not-a-port"));
    }

    /// PHP's OperationRequestFingerprint for `firewall:deny` differs from allow's only by the route default.
    #[test]
    fn the_deny_fingerprint_names_its_action() {
        use sha2::Digest as _;
        let body = br#"{"protocol":"tcp","port":"8080","source":"10.231.1.1"}"#;
        let outer = r#"{"target":{"node":2,"firewall_action":"deny"},"input":"{\"port\":\"8080\",\"protocol\":\"tcp\",\"source\":\"10.231.1.1\"}"}"#;
        assert_eq!(
            firewall::fingerprint_for(Kind::Deny, 2, body),
            hex::encode(sha2::Sha256::digest(outer.as_bytes()))
        );
        assert_ne!(
            firewall::fingerprint_for(Kind::Deny, 2, body),
            firewall::fingerprint_for(Kind::Allow, 2, body)
        );
    }
}
