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
}
