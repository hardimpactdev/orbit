//! Objects between the Gateway and a node: Instance exports, seed archives and database dumps. They live in JetStream
//! object store buckets the Gateway makes, two per node:
//!
//! - [`out_bucket`] `<prefix>-out-<node>`: the node writes its exports there. It may only publish into the bucket's
//!   subjects ([`chunk_subject`], [`meta_subject`]); it has no read API on any bucket.
//! - [`in_bucket`] `<prefix>-in-<node>`: only the Gateway writes there. The node reads an object through the Gateway's
//!   object relay ([`crate::subject::object_read`]), one chunk per request; the Gateway answers only on the node's own
//!   inbox.
//!
//! A node never holds a JetStream read API: the server sends a read's answer to whatever reply subject the request
//! names, so a node that could read stored bytes could publish them on any subject, another node's orders included.

use async_nats::HeaderMap;
use async_nats::jetstream::object_store::{ObjectInfo, ObjectOptions};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt as _};

/// `<prefix>-in-<node>`: what the Gateway hands node `node`.
pub fn in_bucket(prefix: &str, node: &str) -> String {
    format!("{prefix}-in-{node}")
}

/// `<prefix>-out-<node>`: what node `node` hands the Gateway.
pub fn out_bucket(prefix: &str, node: &str) -> String {
    format!("{prefix}-out-{node}")
}

/// A name a node writes an object under: 8 to 64 letters, digits, `-` or `_` (one subject token).
pub fn is_out_name(name: &str) -> bool {
    (8..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// `$O.<bucket>.C.<name>`: the chunks of an object a node writes. The chunk subject is named after the object, so the
/// Gateway reads exactly the chunks of the object it was told about.
pub fn chunk_subject(bucket: &str, name: &str) -> String {
    format!("$O.{bucket}.C.{name}")
}

/// `$O.<bucket>.M.<base64url name>`: an object's metadata, as the JetStream object store names it.
pub fn meta_subject(bucket: &str, name: &str) -> String {
    let encoded = base64::engine::general_purpose::URL_SAFE.encode(name);
    format!("$O.{bucket}.M.{encoded}")
}

/// A node's request for the next chunk of object `name` in its own in-bucket: the first chunk stored after stream
/// sequence `after` (0 for the first chunk).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadRequest {
    pub name: String,
    pub after: u64,
}

/// The header of a relay answer that carries a chunk: the chunk's stream sequence, the `after` of the next request.
pub const SEQ_HEADER: &str = "Orbit-Object-Seq";
/// The header of a relay answer without a chunk, with one of [`END`], [`MISSING`] or [`FAILED`].
pub const STATUS_HEADER: &str = "Orbit-Object-Status";
/// The object has no chunk after `after`.
pub const END: &str = "end";
/// The object is not in the node's in-bucket.
pub const MISSING: &str = "missing";
/// The Gateway could not read the object.
pub const FAILED: &str = "failed";

/// The chunk size of the objects a node writes.
pub const CHUNK: usize = 128 * 1024;

/// What a node wrote: its size and SHA-256 (lowercase hex).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    pub bytes: u64,
    pub sha256: String,
}

/// JetStream optimistic-concurrency header ensuring a chunk/metadata subject matches the expected
/// prior stream sequence (`0` means the subject must never have been written before).
pub const EXPECTED_LAST_SUBJECT_SEQUENCE: &str = "Nats-Expected-Last-Subject-Sequence";

/// Builds headers that require the target subject's last JetStream stream sequence to equal
/// `expected_seq` (`0` enforces create-once: fails if any prior chunk or metadata exists).
#[must_use]
pub fn expected_last_subject_seq_headers(expected_seq: u64) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(EXPECTED_LAST_SUBJECT_SEQUENCE, expected_seq.to_string());
    headers
}

/// Builds object-store metadata headers (`Nats-Rollup: sub`), optionally requiring create-once
/// (`Nats-Expected-Last-Subject-Sequence: 0`).
#[must_use]
fn meta_headers(create_once: bool) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("Nats-Rollup", "sub");
    if create_once {
        headers.insert(EXPECTED_LAST_SUBJECT_SEQUENCE, "0");
    }
    headers
}

/// Writes `data` as object `name` into the node's out-bucket `bucket`: its chunks on [`chunk_subject`], each stored
/// before the next goes, then its metadata in the JetStream object store's own format on [`meta_subject`]. A node may
/// only publish into its out-bucket, so this reads nothing back. Stops past `limit` bytes.
pub async fn write(
    js: &async_nats::jetstream::Context,
    bucket: &str,
    name: &str,
    data: &mut (impl AsyncRead + Unpin),
    limit: u64,
) -> Result<Written, String> {
    write_inner(js, bucket, name, data, limit, false).await
}

/// Like [`write`], but enforces single-writer create-once semantics via JetStream's
/// `Nats-Expected-Last-Subject-Sequence` header:
///
/// - Chunk 1 requires sequence `0` on [`chunk_subject`], so an interrupted partial upload or reused
///   key can never have bytes appended to it.
/// - Each subsequent chunk requires the exact stream sequence returned by the previous chunk's
///   `PublishAck`, preventing concurrent interleaving.
/// - The final metadata publish also requires sequence `0` on [`meta_subject`], preventing overwrite
///   of an existing or tombstoned object key.
///
/// Uses publish-only operations so it works with a node's publish-scoped out-bucket permissions.
pub async fn write_once(
    js: &async_nats::jetstream::Context,
    bucket: &str,
    name: &str,
    data: &mut (impl AsyncRead + Unpin),
    limit: u64,
) -> Result<Written, String> {
    write_inner(js, bucket, name, data, limit, true).await
}

async fn write_inner(
    js: &async_nats::jetstream::Context,
    bucket: &str,
    name: &str,
    data: &mut (impl AsyncRead + Unpin),
    limit: u64,
    create_once: bool,
) -> Result<Written, String> {
    if !is_out_name(name) {
        return Err(format!("object name {name} is not one subject token"));
    }
    let chunks_subject = chunk_subject(bucket, name);
    let (mut bytes, mut chunks, mut sha256) = (0u64, 0usize, Sha256::new());
    let mut expected_chunk_seq = 0u64;
    let mut buffer = vec![0u8; CHUNK];
    loop {
        let mut filled = 0;
        while filled < CHUNK {
            let n = data
                .read(&mut buffer[filled..])
                .await
                .map_err(|e| format!("read object {name}: {e}"))?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == 0 {
            break;
        }
        bytes += filled as u64;
        if bytes > limit {
            return Err(format!("object {name} holds more than {limit} bytes"));
        }
        chunks += 1;
        sha256.update(&buffer[..filled]);
        let payload = bytes::Bytes::copy_from_slice(&buffer[..filled]);
        let ack = if create_once {
            let headers = expected_last_subject_seq_headers(expected_chunk_seq);
            js.publish_with_headers(chunks_subject.clone(), headers, payload)
                .await
                .map_err(|e| format!("send object {name}: {e}"))?
                .await
                .map_err(|e| format!("send object {name}: {e}"))?
        } else {
            js.publish(chunks_subject.clone(), payload)
                .await
                .map_err(|e| format!("send object {name}: {e}"))?
                .await
                .map_err(|e| format!("send object {name}: {e}"))?
        };
        expected_chunk_seq = ack.sequence;
        if filled < CHUNK {
            break;
        }
    }
    let digest = sha256.finalize();
    let info = ObjectInfo {
        name: name.to_owned(),
        description: None,
        metadata: Default::default(),
        headers: None,
        options: Some(ObjectOptions {
            link: None,
            max_chunk_size: Some(CHUNK),
        }),
        bucket: bucket.to_owned(),
        nuid: name.to_owned(),
        size: usize::try_from(bytes).map_err(|_| format!("object {name} is too large"))?,
        chunks,
        modified: None,
        digest: Some(format!(
            "SHA-256={}",
            base64::engine::general_purpose::URL_SAFE.encode(digest)
        )),
        deleted: false,
    };
    let headers = meta_headers(create_once);
    let meta = serde_json::to_vec(&info).map_err(|e| format!("object {name} metadata: {e}"))?;
    js.publish_with_headers(meta_subject(bucket, name), headers, meta.into())
        .await
        .map_err(|e| format!("send object {name} metadata: {e}"))?
        .await
        .map_err(|e| format!("send object {name} metadata: {e}"))?;
    Ok(Written {
        bytes,
        sha256: digest.iter().map(|b| format!("{b:02x}")).collect(),
    })
}

/// Why a read through the relay stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// The object is not in the node's in-bucket.
    Missing,
    /// The relay did not answer, or could not read the object.
    Failed(String),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("the object is not in the node's in-bucket"),
            Self::Failed(e) => write!(f, "the object relay failed: {e}"),
        }
    }
}

/// Reads object `name` from the node's own in-bucket through the Gateway's object relay, one chunk per request. The
/// request goes with a reply subject in the node's inbox (the client's inbox prefix), where the relay answers.
pub struct Reader {
    client: async_nats::Client,
    subject: String,
    name: String,
    after: u64,
    done: bool,
}

impl Reader {
    pub fn new(client: async_nats::Client, prefix: &str, node: &str, name: &str) -> Self {
        Self {
            client,
            subject: crate::subject::object_read(prefix, node),
            name: name.to_owned(),
            after: 0,
            done: false,
        }
    }

    /// The next chunk, or None after the last one.
    pub async fn next(&mut self) -> Result<Option<bytes::Bytes>, ReadError> {
        if self.done {
            return Ok(None);
        }
        let request = serde_json::to_vec(&ReadRequest {
            name: self.name.clone(),
            after: self.after,
        })
        .map_err(|e| ReadError::Failed(e.to_string()))?;
        let answer = self
            .client
            .request(self.subject.clone(), request.into())
            .await
            .map_err(|e| ReadError::Failed(e.to_string()))?;
        let header = |name: &str| {
            answer
                .headers
                .as_ref()
                .and_then(|h| h.get(name))
                .map(|v| v.as_str().to_owned())
        };
        if let Some(seq) = header(SEQ_HEADER) {
            self.after = seq
                .parse()
                .map_err(|_| ReadError::Failed("an unreadable chunk sequence".into()))?;
            return Ok(Some(answer.payload));
        }
        match header(STATUS_HEADER).as_deref() {
            Some(END) => {
                self.done = true;
                Ok(None)
            }
            Some(MISSING) => Err(ReadError::Missing),
            _ => Err(ReadError::Failed(
                "the relay could not read the object".into(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_and_subjects() {
        assert_eq!(in_bucket("alt", "beast"), "alt-in-beast");
        assert_eq!(out_bucket("alt", "beast"), "alt-out-beast");
        assert_eq!(
            chunk_subject("alt-out-beast", "op-00000042"),
            "$O.alt-out-beast.C.op-00000042"
        );
        assert_eq!(
            meta_subject("alt-out-beast", "op-00000042"),
            "$O.alt-out-beast.M.b3AtMDAwMDAwNDI="
        );
        assert!(is_out_name("0b9f3c1e-op-42"));
        assert!(!is_out_name("short"));
        assert!(!is_out_name("a.b.c.d.e.f"));
        assert!(!is_out_name(&"a".repeat(65)));
    }

    #[test]
    fn write_once_headers_enforce_create_once_and_sequence_chaining() {
        let first = expected_last_subject_seq_headers(0);
        assert_eq!(
            first
                .get(EXPECTED_LAST_SUBJECT_SEQUENCE)
                .map(|v| v.as_str()),
            Some("0")
        );
        let next = expected_last_subject_seq_headers(42);
        assert_eq!(
            next.get(EXPECTED_LAST_SUBJECT_SEQUENCE).map(|v| v.as_str()),
            Some("42")
        );

        let once_meta = meta_headers(true);
        assert_eq!(
            once_meta.get("Nats-Rollup").map(|v| v.as_str()),
            Some("sub")
        );
        assert_eq!(
            once_meta
                .get(EXPECTED_LAST_SUBJECT_SEQUENCE)
                .map(|v| v.as_str()),
            Some("0")
        );

        let plain_meta = meta_headers(false);
        assert_eq!(
            plain_meta.get("Nats-Rollup").map(|v| v.as_str()),
            Some("sub")
        );
        assert!(plain_meta.get(EXPECTED_LAST_SUBJECT_SEQUENCE).is_none());
    }
}
