//! Hub-owned internet policy, independent of model forwarding.

use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, net::SocketAddr};

/// Complete replacement for one node.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Snapshot {
    pub revision: u64,
    pub origin: Option<SocketAddr>,
    pub instances: BTreeMap<u64, Instance>,
}

/// An empty allow list leaves the public IPv4 filter unchanged.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Instance {
    pub allow: Vec<String>,
}

pub fn bucket(prefix: &str) -> String {
    format!("{prefix}_egress_policy")
}

pub fn updates(prefix: &str, node: &str) -> String {
    format!("$KV.{}.{node}", bucket(prefix))
}

pub fn request(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.egress_policy")
}

impl Snapshot {
    /// Keep ordinary snapshots readable. Large unions repeat the same domains across
    /// Instances, so gzip the complete JSON document when it would exceed a NATS frame.
    pub fn encode(&self, max_payload: usize) -> std::io::Result<Vec<u8>> {
        use std::io::Write as _;
        let json = serde_json::to_vec(self)?;
        if json.len() <= max_payload {
            return Ok(json);
        }
        let mut writer = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        writer.write_all(&json)?;
        let compressed = writer.finish()?;
        if compressed.len() > max_payload {
            return Err(std::io::Error::other(
                "egress snapshot exceeds broker payload limit",
            ));
        }
        Ok(compressed)
    }

    /// Read a full snapshot from either the KV or request/reply transport.
    pub fn decode(payload: &[u8]) -> serde_json::Result<Self> {
        if payload.starts_with(&[0x1f, 0x8b]) {
            serde_json::from_reader(std::io::BufReader::new(flate2::read::GzDecoder::new(
                payload,
            )))
        } else {
            serde_json::from_slice(payload)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn egress_snapshot_large_unions_fit_one_frame() {
        let snapshot = Snapshot {
            revision: 1,
            origin: None,
            instances: (1..=100)
                .map(|id| {
                    (
                        id,
                        Instance {
                            allow: (0..256)
                                .map(|n| format!("{n}.{}.example.org", "a".repeat(55)))
                                .collect(),
                        },
                    )
                })
                .collect(),
        };
        let limit = 1024 * 1024;
        assert!(serde_json::to_vec(&snapshot).unwrap().len() > limit);
        let wire = snapshot.encode(limit).unwrap();
        assert!(wire.len() <= limit);
        assert_eq!(Snapshot::decode(&wire).unwrap(), snapshot);
    }
}
