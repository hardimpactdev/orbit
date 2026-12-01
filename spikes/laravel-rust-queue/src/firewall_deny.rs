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
//! Deny has no record-only branch: the guard refuses where allow would skip. The guard reads its protected ports before
//! store_rule's transaction (PHP reads them inside it); a role or setting changing between the two is the only difference.

use std::net::SocketAddr;

use laravel::axum::body::Bytes;
use laravel::axum::extract::{ConnectInfo, Path};
use laravel::axum::http::{HeaderMap, StatusCode};
use laravel::axum::response::Response;
use serde_json::{Value, json};

use crate::activity_http::{Answer, error, gateway_db, request_id, respond};
use crate::firewall::{self, Key, Kind, TargetNode};

pub async fn deny(ConnectInfo(peer): ConnectInfo<SocketAddr>, Path(node): Path<String>, headers: HeaderMap, body: Bytes) -> Response {
    let request_id = request_id(&headers);
    let values: Vec<String> = headers.get_all("idempotency-key").iter().map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned()).collect();
    let key = (!values.is_empty()).then_some(values);
    let (status, body) = admitted(peer, &node, &body, key, &request_id).await;
    respond(status, &request_id, body)
}

/// The route as HTTP and MCP run it, from the request's raw body; on a 202 for a new run, the engine's start follows the commit.
pub async fn admitted(peer: SocketAddr, node: &str, content: &[u8], key: Key, request_id: &str) -> (StatusCode, Value) {
    firewall::started(admit(peer, node, content, key, request_id).await, Kind::Deny.name()).await
}

async fn admit(peer: SocketAddr, node: &str, content: &[u8], key: Key, request_id: &str) -> laravel::Result<(Answer, Option<i64>)> {
    let prelude = match firewall::prelude(peer, node, content, key, Kind::Deny, request_id).await? {
        Ok(prelude) => prelude,
        Err(answer) => return Ok((answer, None)),
    };
    let data = match firewall::validated(&prelude.input) {
        Ok(data) => data,
        Err(details) => return Ok((error(StatusCode::UNPROCESSABLE_ENTITY, "validation.failed", "The request data is invalid.", details), None)),
    };
    // A catalog that PHP's guard would throw on is the refusal too, so store_rule still answers the Linux check first.
    let refused = match protected_ports(&prelude.target).await? {
        Ok(ports) => guard(&ports, &data.port).map(|protected| {
            error(StatusCode::UNPROCESSABLE_ENTITY, "firewall.protected_port",
                &format!("A deny on port {} would block Orbit's port {protected} on this Node.", data.port), json!({}))
        }),
        Err(thrown) => Some(thrown),
    };
    firewall::store_rule(&prelude.target, &data, Kind::Deny, prelude.consumer, prelude.keyed.as_ref(), request_id, refused).await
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
fn guard(protected: &[String], port: &str) -> Option<String> {
    let mut seen: Vec<&String> = Vec::new();
    for entry in protected {
        if seen.contains(&entry) {
            continue;
        }
        seen.push(entry);
        if overlaps(entry, port) {
            return Some(entry.clone());
        }
    }
    None
}

/// FirewallProtectedPorts::entries' ports, in its order: SSH 22, the public (recovery) SSH port and the VPN port, then the
/// target's managed desired rules and every role's owned rules (crate::firewall_desired::protected_entries).
/// Where PHP's catalog throws, the inner Err is its answer (an API error keeps its status and code, else 500).
async fn protected_ports(node: &TargetNode) -> laravel::Result<Result<Vec<String>, Answer>> {
    let vpn_port = gateway_db()?
        .query("select value from settings where key = 'vpn.port' and is_secret = 0 order by scope_type = 'gateway' desc limit 1")
        .scalar::<String>()
        .await?
        .unwrap_or_else(|| "51820".to_owned());
    let mut ports = vec!["22".to_owned(), node.public_ssh_port.to_string(), vpn_port];
    match crate::firewall_desired::protected_entries(node.id).await {
        Ok(entries) => ports.extend(entries.into_iter().map(|entry| entry.port)),
        Err(thrown) => return Ok(Err(thrown.answer())),
    }
    Ok(Ok(ports))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guard_refuses_any_overlap_with_a_protected_port() {
        let protected = ["22".to_owned(), "2222".to_owned(), "51820".to_owned()];
        assert_eq!(guard(&protected, "22"), Some("22".into()));
        assert_eq!(guard(&protected, "20:30"), Some("22".into()));
        assert_eq!(guard(&protected, "2000:3000"), Some("2222".into()));
        assert_eq!(guard(&protected, "51820"), Some("51820".into()));
        assert_eq!(guard(&protected, "1:65535"), Some("22".into()));
        assert_eq!(guard(&protected, "23"), None);
        assert_eq!(guard(&protected, "8443"), None);
        // A public SSH port of 22 repeats an entry; the guard reads each port once, in order.
        assert_eq!(guard(&["22".into(), "22".into(), "51820".into()], "51819:51821"), Some("51820".into()));
    }

    #[test]
    fn overlaps_matches_php() {
        assert!(overlaps("22", "22") && overlaps("20:30", "22") && overlaps("22", "20:30") && overlaps("30:40", "40:50"));
        assert!(!overlaps("21", "22") && !overlaps("23:30", "22") && !overlaps("10:20", "21:30"));
    }

    /// PHP's OperationRequestFingerprint for `firewall:deny` differs from allow's only by the route default.
    #[test]
    fn the_deny_fingerprint_names_its_action() {
        use sha2::Digest as _;
        let body = br#"{"protocol":"tcp","port":"8080","source":"10.231.1.1"}"#;
        let outer = r#"{"target":{"node":2,"firewall_action":"deny"},"input":"{\"port\":\"8080\",\"protocol\":\"tcp\",\"source\":\"10.231.1.1\"}"}"#;
        assert_eq!(firewall::fingerprint_for(Kind::Deny, 2, body), hex::encode(sha2::Sha256::digest(outer.as_bytes())));
        assert_ne!(firewall::fingerprint_for(Kind::Deny, 2, body), firewall::fingerprint_for(Kind::Allow, 2, body));
    }
}
