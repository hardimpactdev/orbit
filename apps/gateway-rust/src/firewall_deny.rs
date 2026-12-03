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

use laravel::axum::Extension;
use laravel::axum::body::Bytes;
use laravel::axum::extract::{ConnectInfo, Path};
use laravel::axum::http::{HeaderMap, StatusCode};
use laravel::axum::response::Response;
use serde_json::Value;

use crate::activity_http::{Answer, error, request_id, respond};
use crate::firewall::{self, Admission, Kind};
use crate::firewall_ingress::PhpIngress;

pub async fn deny(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(node): Path<String>,
    ingress: Option<Extension<PhpIngress>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request_id = request_id(&headers);
    let key = firewall::IdempotencyKey::from_http(&headers, ingress);
    let (status, body) = admitted(peer, &node, &body, key, &request_id).await;
    respond(status, &request_id, body)
}

/// HTTP and MCP share this admission path. A new run publishes its start after the database commit.
pub async fn admitted(
    peer: SocketAddr,
    node: &str,
    content: &[u8],
    key: Admission,
    request_id: &str,
) -> (StatusCode, Value) {
    firewall::started(
        admit(peer, node, content, key, request_id).await,
        Kind::Deny.name(),
    )
    .await
}

async fn admit(
    peer: SocketAddr,
    node: &str,
    content: &[u8],
    key: Admission,
    request_id: &str,
) -> laravel::Result<(Answer, Option<i64>)> {
    let prelude = match firewall::prelude(peer, node, content, key, Kind::Deny, request_id).await? {
        Ok(prelude) => prelude,
        Err(answer) => return Ok((answer, None)),
    };
    let data = match firewall::validated(&prelude.input) {
        Ok(data) => data,
        Err(details) => {
            return Ok((
                error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "validation.failed",
                    "The request data is invalid.",
                    details,
                ),
                None,
            ));
        }
    };
    firewall::store_rule(&prelude, &data, Kind::Deny, request_id).await
}

/// FirewallProtectedPorts::overlaps: two ports or ranges share at least one port.
fn overlaps(left: &str, right: &str) -> bool {
    let range = |p: &str| -> (u32, u32) {
        let mut parts = p.split(':').map(|x| x.parse::<u32>().unwrap_or(0));
        let a = parts.next().unwrap_or(0);
        (a, parts.next().unwrap_or(a))
    };
    let (a, b) = (range(left), range(right));
    a.0 <= b.1 && b.0 <= a.1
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
