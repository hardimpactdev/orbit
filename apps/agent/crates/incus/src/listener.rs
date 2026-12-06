use std::net::SocketAddr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{connect, input, Failure};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    socket: Option<String>,
    address: SocketAddr,
    timeout_ms: u64,
}

/// The configured Incus listener and its public TLS identity.
#[derive(Debug, Serialize)]
pub struct Listener {
    address: SocketAddr,
    certificate: String,
}

/// Read the TLS identity only when the exact expected listener address is configured.
///
/// # Errors
/// Refuses unspecified addresses, an absent or different listener, and missing TLS identity.
pub fn listener_read(raw: &Value) -> Result<Listener, Failure> {
    let order: Input = input(raw)?;
    if order.address.ip().is_unspecified() || order.address.port() == 0 {
        return Err(Failure::new(
            "incus.input_invalid",
            "expected a specific listener",
        ));
    }
    let client = connect(order.socket.as_deref(), order.timeout_ms, &[])?;
    let (server, _) = client
        .get("/1.0")?
        .ok_or_else(|| Failure::new("incus.api_failed", "no server document"))?;
    let address = server["config"]["core.https_address"]
        .as_str()
        .and_then(|address| address.parse().ok());
    if address != Some(order.address) {
        return Err(Failure::new(
            "incus.listener_mismatch",
            "another listener is configured",
        ));
    }
    let certificate = server["environment"]["certificate"]
        .as_str()
        .filter(|pem| pem.starts_with("-----BEGIN CERTIFICATE-----\n") && pem.len() <= 16_384)
        .ok_or_else(|| Failure::new("incus.api_failed", "no server TLS certificate"))?;
    Ok(Listener {
        address: order.address,
        certificate: certificate.to_owned(),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnsureInput {
    socket: Option<String>,
    state: crate::State,
    address: SocketAddr,
    trust_name: String,
    timeout_ms: u64,
}

/// One proof seed listener retired (state `absent`, the only state): the server's `core.https_address` is unset only while
/// it is the admitted address, and only the trust entries of the admitted name are removed. Another listener address or
/// another trust entry is someone else's and stays. Answers the number of changes.
///
/// # Errors
/// Refuses a present state, an unspecified address and an unsafe trust name, and fails on an API error.
pub fn listener_ensure(raw: &Value) -> Result<u32, Failure> {
    let order: EnsureInput = input(raw)?;
    let named = |name: &str| {
        (1..=64).contains(&name.len())
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    };
    if !matches!(order.state, crate::State::Absent)
        || order.address.ip().is_unspecified()
        || order.address.port() == 0
        || !named(&order.trust_name)
    {
        return Err(Failure::new(
            "incus.input_invalid",
            "a listener retires to absent, at a specific address, with a plain trust name",
        ));
    }
    let client = connect(order.socket.as_deref(), order.timeout_ms, &[])?;
    let mut changes = 0;
    let (server, etag) = client
        .get("/1.0")?
        .ok_or_else(|| Failure::new("incus.api_failed", "no server document"))?;
    let address = server["config"]["core.https_address"]
        .as_str()
        .and_then(|address| address.parse::<SocketAddr>().ok());
    if address == Some(order.address) {
        client.change(
            "PATCH",
            "/1.0",
            Some(&serde_json::json!({"config": {"core.https_address": ""}})),
            etag.as_deref(),
        )?;
        changes += 1;
    }
    let (trusted, _) = client
        .get("/1.0/certificates?recursion=1")?
        .unwrap_or((Value::Array(Vec::new()), None));
    let entries = trusted
        .as_array()
        .ok_or_else(|| Failure::new("incus.api_failed", "the trust list is not a list"))?;
    for entry in entries.iter().filter(|entry| entry["name"] == order.trust_name.as_str()) {
        let fingerprint = entry["fingerprint"]
            .as_str()
            .filter(|fingerprint| {
                (8..=64).contains(&fingerprint.len())
                    && fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
            .ok_or_else(|| Failure::new("incus.api_failed", "a trust entry without a fingerprint"))?;
        client.change("DELETE", &format!("/1.0/certificates/{fingerprint}"), None, None)?;
        changes += 1;
    }
    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;
    use serde_json::json;

    #[test]
    fn identity_is_returned_only_for_the_admitted_listener() {
        let fake = Fake::new();
        let certificate = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        fake.insert(
            "/1.0",
            json!({
                "config": {"core.https_address": "192.0.2.1:8444"},
                "environment": {"certificate": certificate},
            }),
        );
        let mut order = json!({
            "socket": fake.socket(),
            "address": "192.0.2.1:8444",
            "timeout_ms": 5000,
        });
        let identity = listener_read(&order).expect("listener identity");
        assert_eq!(identity.certificate, certificate);
        order["address"] = json!("192.0.2.2:8444");
        assert_eq!(
            listener_read(&order).err().unwrap().code,
            "incus.listener_mismatch"
        );
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
    }

    #[test]
    fn retires_only_the_admitted_listener_and_named_trust() {
        let fake = Fake::new();
        fake.insert("/1.0", json!({"config": {"core.https_address": "192.0.2.1:8444"}}));
        fake.insert(
            "/1.0/certificates?recursion=1",
            json!([
                {"name": "orbit-proof-seeds", "fingerprint": "aaaaaaaaaaaaaaaa"},
                {"name": "someone-else", "fingerprint": "bbbbbbbbbbbbbbbb"},
            ]),
        );
        fake.insert("/1.0/certificates/aaaaaaaaaaaaaaaa", json!({}));
        fake.insert("/1.0/certificates/bbbbbbbbbbbbbbbb", json!({}));
        let order = json!({"socket": fake.socket(), "state": "absent", "address": "192.0.2.1:8444",
                           "trust_name": "orbit-proof-seeds", "timeout_ms": 5000});
        assert_eq!(listener_ensure(&order).expect("retired"), 2);
        assert!(fake.doc("/1.0").unwrap()["config"].get("core.https_address").is_none());
        assert!(fake.doc("/1.0/certificates/aaaaaaaaaaaaaaaa").is_none());
        assert!(fake.doc("/1.0/certificates/bbbbbbbbbbbbbbbb").is_some());
    }

    #[test]
    fn leaves_another_listener_and_refuses_unsafe_orders() {
        let fake = Fake::new();
        fake.insert("/1.0", json!({"config": {"core.https_address": "192.0.2.9:8443"}}));
        fake.insert("/1.0/certificates?recursion=1", json!([]));
        let mut order = json!({"socket": fake.socket(), "state": "absent", "address": "192.0.2.1:8444",
                               "trust_name": "orbit-proof-seeds", "timeout_ms": 5000});
        assert_eq!(listener_ensure(&order).expect("nothing of ours"), 0);
        assert_eq!(fake.doc("/1.0").unwrap()["config"]["core.https_address"], "192.0.2.9:8443");
        for (key, value) in [("state", json!("present")), ("address", json!("0.0.0.0:8444")), ("trust_name", json!("a b"))] {
            let mut bad = order.clone();
            bad[key] = value;
            assert_eq!(listener_ensure(&bad).unwrap_err().code, "incus.input_invalid");
        }
        order["trust_name"] = json!("orbit-proof-seeds");
    }
}
