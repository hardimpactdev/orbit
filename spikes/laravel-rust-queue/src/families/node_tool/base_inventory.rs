use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::time::Instant;

use super::control_ssh::{Endpoint, HostKey, ReadError, SshIdentity};

const NODE_ID: i64 = 17;
const PROFILE: &str = "services";
const SOURCE: &str = include_str!(
    "../../../../../swamp/extensions/behaviors/operations/node-base-inventory/collect.py"
);
const SOURCE_SHA256: &str = "602ea76363c2d9344221c23ec1e7ee33413c63ccabab9e4c349d9f5b0c580417";

/// Frozen inventory intent and the verifier resolved by the bound Operation owner.
#[derive(Serialize)]
pub(super) struct Input<'a> {
    pub operation_id: i64,
    pub node_id: i64,
    pub profile: &'a str,
    pub expected: &'a Value,
    pub websocket_port: u16,
    pub backing_containers: &'a [String],
}

pub(super) async fn collect(
    identity: &SshIdentity<'_>,
    endpoint: &Endpoint<'_>,
    pin: &HostKey,
    admission: &Input<'_>,
    verifier: &str,
    deadline: Instant,
) -> Result<Value, ReadError> {
    if admission.operation_id <= 0
        || admission.node_id != NODE_ID
        || admission.profile != PROFILE
        || verifier.len() != 64
        || !verifier
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || admission.backing_containers.len() > 64
        || !admission.expected.as_object().is_some_and(|expected| {
            expected.values().all(|digest| {
                digest.as_str().is_some_and(|s| {
                    s.len() == 64
                        && s.bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                })
            })
        })
        || hex::encode(Sha256::digest(SOURCE.as_bytes())) != SOURCE_SHA256
    {
        return Err(ReadError::Invalid);
    }
    let private =
        serde_json::to_vec(&serde_json::json!({"admission": admission, "verifier": verifier}))
            .map_err(|_| ReadError::Invalid)?;
    if private.len() > 32 * 1024 {
        return Err(ReadError::Invalid);
    }
    let source = SOURCE.replace('\'', "'\\''");
    let command = format!(
        "sudo -n /usr/bin/python3 -B -c '{source}' {NODE_ID} {}",
        admission.operation_id
    );
    let bytes = identity
        .read(
            endpoint,
            pin,
            &command,
            &private,
            128 * 1024,
            deadline,
            Duration::from_secs(90),
        )
        .await?;
    let report: Value = serde_json::from_slice(&bytes).map_err(|_| ReadError::Output)?;
    if report["node_id"] != NODE_ID
        || report["profile"] != PROFILE
        || report.to_string().contains(verifier)
    {
        return Err(ReadError::Output);
    }
    // The Gateway owner must apply the stock strict receipt schema before projection.
    Ok(report)
}
