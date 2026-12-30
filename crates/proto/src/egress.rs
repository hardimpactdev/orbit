//! Hub-owned internet policy, independent of model forwarding.

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::io::{self, Error};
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

/// A node can fetch only its own current parts. An empty request is the normal bootstrap.
#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    Import,
    Part { revision: u64, index: usize },
}

/// The commit record for a document larger than one broker frame.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub revision: u64,
    pub parts: usize,
    pub digest: String,
}

impl Manifest {
    pub fn parse(head: &[u8]) -> Option<Self> {
        serde_json::from_slice(head).ok()
    }

    pub fn key(&self, node: &str, index: usize) -> String {
        format!("part.{node}.{}.{index}", self.digest)
    }

    fn verify(&self, body: &[u8]) -> io::Result<()> {
        if format!("{:x}", Sha256::digest(body)) != self.digest
            || Snapshot::decode(body)?.revision != self.revision
        {
            return Err(Error::other("inconsistent egress snapshot"));
        }
        Ok(())
    }
}

/// [`assemble_from`] the Hub over NATS, on the node's request `subject`.
pub async fn assemble(
    client: &async_nats::Client,
    subject: &str,
    head: Bytes,
) -> io::Result<Bytes> {
    assemble_from(head, |part| async move {
        let reply = client.request(subject.to_owned(), part.into()).await;
        reply.map(|reply| reply.payload).map_err(Error::other)
    })
    .await
}

/// Fetch a complete snapshot before exposing any of it to the policy writer. `ask` answers one encoded [`Request`].
pub async fn assemble_from<F: Future<Output = io::Result<Bytes>>>(
    head: Bytes,
    ask: impl Fn(Vec<u8>) -> F,
) -> io::Result<Bytes> {
    let Some(manifest) = Manifest::parse(&head) else {
        return Ok(head);
    };
    let mut body = Vec::new();
    for index in 0..manifest.parts {
        let request = Request::Part {
            revision: manifest.revision,
            index,
        };
        let part = ask(serde_json::to_vec(&request)?).await?;
        if part.is_empty() {
            return Err(Error::other("egress revision changed during fetch"));
        }
        body.extend_from_slice(&part);
    }
    manifest.verify(&body)?;
    Ok(body.into())
}

impl Snapshot {
    /// Ordinary snapshots are inline. Oversized snapshots have a small commit record
    /// and immutable chunks named by the digest of the complete document.
    pub fn encode(&self, max_payload: usize) -> io::Result<(Bytes, Vec<Bytes>)> {
        use std::io::Write as _;
        let json = serde_json::to_vec(self)?;
        if json.len() <= max_payload {
            return Ok((json.into(), vec![]));
        }
        let mut writer = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        writer.write_all(&json)?;
        let compressed = Bytes::from(writer.finish()?);
        if compressed.len() <= max_payload {
            return Ok((compressed, vec![]));
        }
        if max_payload == 0 {
            return Err(Error::other("no egress payload budget"));
        }
        let manifest = Manifest {
            revision: self.revision,
            digest: format!("{:x}", Sha256::digest(&compressed)),
            parts: compressed.len().div_ceil(max_payload),
        };
        let head = serde_json::to_vec(&manifest)?;
        if head.len() > max_payload {
            return Err(Error::other("egress manifest exceeds frame"));
        }
        let parts = (0..compressed.len())
            .step_by(max_payload)
            .map(|start| compressed.slice(start..(start + max_payload).min(compressed.len())))
            .collect();
        Ok((head.into(), parts))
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
    fn egress_snapshot_large_varied_domains() {
        let mut seed = 42_u64;
        let allow: Vec<String> = (0..256)
            .map(|_| {
                (0..4)
                    .map(|_| {
                        (0..62)
                            .map(|_| {
                                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                                char::from(b'a' + ((seed >> 32) % 26) as u8)
                            })
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join(".")
            })
            .collect();
        let snapshot = Snapshot {
            revision: 1,
            origin: None,
            instances: (1..=32)
                .map(|id| {
                    (
                        id,
                        Instance {
                            allow: allow.clone(),
                        },
                    )
                })
                .collect(),
        };
        let limit = 1024 * 1024;
        assert!(serde_json::to_vec(&snapshot).unwrap().len() > limit);
        let (head, parts) = snapshot.encode(limit).unwrap();
        let manifest = Manifest::parse(&head).unwrap();
        assert!(parts.len() > 1 && parts.iter().all(|part| part.len() <= limit));
        let body = parts.concat();
        manifest.verify(&body).unwrap();
        assert_eq!(Snapshot::decode(&body).unwrap(), snapshot);
        assert!(manifest.verify(&parts[0]).is_err());
    }
}
