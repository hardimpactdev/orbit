//! Objects between the Hub and a node: Instance exports, seed archives and database dumps. They live in JetStream
//! object store buckets the Hub makes, two per node:
//!
//! - [`out_bucket`] `<prefix>-out-<node>`: the node writes its exports there. It may only publish into the bucket's
//!   subjects ([`chunk_subject`], [`meta_subject`]); it has no read API on any bucket.
//! - [`in_bucket`] `<prefix>-in-<node>`: only the Hub writes there. The node reads an object through the Hub's
//!   object relay ([`crate::subject::object_read`]), one window of chunks per request: the Hub checks the request and
//!   has `nats-server` send the chunks straight to the node's own inbox (a batched JetStream direct get).
//!
//! A node never holds a JetStream read API: the server sends a read's answer to whatever reply subject the request
//! names, so a node that could read stored bytes could publish them on any subject, another node's orders included.

use async_nats::HeaderMap;
use async_nats::jetstream::object_store::{ObjectInfo, ObjectOptions};
use base64::Engine as _;
use bytes::Bytes;
use futures::StreamExt as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt as _};

#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod test_nats;

/// `<prefix>-in-<node>`: what the Hub hands node `node`.
pub fn in_bucket(prefix: &str, node: &str) -> String {
    format!("{prefix}-in-{node}")
}

/// `<prefix>-out-<node>`: what node `node` hands the Hub.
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
/// Hub reads exactly the chunks of the object it was told about.
pub fn chunk_subject(bucket: &str, name: &str) -> String {
    format!("$O.{bucket}.C.{name}")
}

/// `$O.<bucket>.M.<base64url name>`: an object's metadata, as the JetStream object store names it.
pub fn meta_subject(bucket: &str, name: &str) -> String {
    let encoded = base64::engine::general_purpose::URL_SAFE.encode(name);
    format!("$O.{bucket}.M.{encoded}")
}

/// A node's request for the next chunks of object `name` in its own in-bucket: those stored after stream sequence
/// `after` (0 for the first chunk).
///
/// With `batch`, `nats-server` answers with up to `batch` chunks, stopping once `max_bytes` are sent, and then a
/// `204 EOB` that says how many chunks are left. The Hub caps both. Without `batch`, the Hub answers with one
/// chunk under [`SEQ_HEADER`]. In both cases it refuses or ends a read itself with [`STATUS_HEADER`].
///
/// `inbox` is where `nats-server` sends a window, a subject in the node's own inbox. What the Hub answers itself goes
/// to the request's reply subject, and so does a window without `inbox`. The two differ once a request crosses NATS
/// accounts: the Hub then sees a reply subject of the server's own (`_R_.`), which a direct get refuses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadRequest {
    pub name: String,
    pub after: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox: Option<String>,
}

/// The window a [`Reader`] asks for: at most this many chunks and bytes in flight to the node.
const WINDOW_CHUNKS: u32 = 8;
const WINDOW_BYTES: u64 = 4 * 1024 * 1024;

/// How long a [`Reader`] waits for each message of a window when its client has no request timeout.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// The headers `nats-server` puts on a direct get's chunks (sequence) and on its `204 EOB` (chunks left).
const NATS_SEQUENCE: &str = "Nats-Sequence";
const NATS_NUM_PENDING: &str = "Nats-Num-Pending";

/// The header of a relay answer that carries a single chunk: the chunk's stream sequence, the `after` of the next request.
pub const SEQ_HEADER: &str = "Orbit-Object-Seq";
/// The header of a relay answer without a chunk, with one of [`END`], [`MISSING`] or [`FAILED`].
pub const STATUS_HEADER: &str = "Orbit-Object-Status";
/// The object has no chunk after `after`.
pub const END: &str = "end";
/// The object is not in the node's in-bucket.
pub const MISSING: &str = "missing";
/// The Hub could not read the object.
pub const FAILED: &str = "failed";

/// The answer to a [`ReadRequest`] over the message bus: one chunk and its place, or none past the last chunk. No
/// broker stands between the two ends there, so a request's `batch`, `max_bytes` and `inbox` change nothing. A read that
/// fails is refused with [`BUS_MISSING`].
#[derive(Clone, PartialEq, Eq)]
pub struct BusChunk {
    /// The `after` of the next request, exactly as it is: the Hub alone knows what it stands for.
    pub seq: u64,
    pub bytes: Bytes,
}

/// The object is not in the node's in-bucket: the code of a refused read over the message bus.
pub const BUS_MISSING: &str = "object.missing";

impl std::fmt::Debug for BusChunk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "BusChunk({}, {} bytes)", self.seq, self.bytes.len())
    }
}

impl BusChunk {
    /// The answer that carries `chunk`: eight bytes of sequence, then the chunk; nothing at the end.
    #[must_use]
    pub fn encode(chunk: Option<&Self>) -> Bytes {
        let Some(chunk) = chunk else {
            return Bytes::new();
        };
        let mut answer = Vec::with_capacity(8 + chunk.bytes.len());
        answer.extend_from_slice(&chunk.seq.to_be_bytes());
        answer.extend_from_slice(&chunk.bytes);
        answer.into()
    }

    /// Reads an answer. None at the object's end.
    ///
    /// # Errors
    /// The answer is no such thing.
    pub fn decode(answer: &Bytes) -> Result<Option<Self>, &'static str> {
        if answer.is_empty() {
            return Ok(None);
        }
        let (seq, _) = answer
            .split_first_chunk::<8>()
            .ok_or("a chunk without its sequence")?;
        Ok(Some(Self {
            seq: u64::from_be_bytes(*seq),
            bytes: answer.slice(8..),
        }))
    }
}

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

/// One message of the answer to a [`ReadRequest`].
#[derive(Debug, PartialEq, Eq)]
enum Reply {
    /// A chunk of a window, with its stream sequence.
    Chunk(u64),
    /// The window is over; this many chunks follow it.
    WindowEnd(u64),
    /// The only chunk of the answer, from a Hub that sends one chunk per request.
    Single(u64),
    /// No chunk follows `after`.
    End,
    Missing,
}

fn reply(message: &async_nats::Message) -> Result<Reply, ReadError> {
    let header = |name: &str| {
        message
            .headers
            .as_ref()
            .and_then(|h| h.get(name))
            .map(|v| v.as_str())
    };
    let number = |value: Option<&str>, what: &str| {
        value
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or_else(|| ReadError::Failed(format!("an unreadable {what}")))
    };
    if let Some(status) = message.status {
        return match status.as_u16() {
            204 => number(header(NATS_NUM_PENDING), "chunk count").map(Reply::WindowEnd),
            404 => Ok(Reply::End),
            other => Err(ReadError::Failed(format!("unexpected status {other}"))),
        };
    }
    if let Some(seq) = header(NATS_SEQUENCE) {
        return number(Some(seq), "chunk sequence").map(Reply::Chunk);
    }
    if let Some(seq) = header(SEQ_HEADER) {
        return number(Some(seq), "chunk sequence").map(Reply::Single);
    }
    match header(STATUS_HEADER) {
        Some(END) => Ok(Reply::End),
        Some(MISSING) => Ok(Reply::Missing),
        _ => Err(ReadError::Failed(
            "the relay could not read the object".into(),
        )),
    }
}

/// The answer to one [`ReadRequest`], on an inbox of its own.
struct Window {
    messages: async_nats::Subscriber,
    /// Whether a chunk of it arrived.
    started: bool,
}

/// Reads object `name` from the node's own in-bucket through the Hub's object relay, one window of chunks per
/// request. Each request goes with a fresh reply subject in the node's inbox (the client's inbox prefix), where the
/// chunks arrive. The next window is requested once the caller took every chunk of the last one.
pub struct Reader {
    client: async_nats::Client,
    subject: String,
    name: String,
    after: u64,
    done: bool,
    window: Option<Window>,
}

impl Reader {
    pub fn new(client: async_nats::Client, prefix: &str, node: &str, name: &str) -> Self {
        Self {
            client,
            subject: crate::subject::object_read(prefix, node),
            name: name.to_owned(),
            after: 0,
            done: false,
            window: None,
        }
    }

    /// The next chunk, or None after the last one.
    pub async fn next(&mut self) -> Result<Option<bytes::Bytes>, ReadError> {
        if self.done {
            return Ok(None);
        }
        let chunk = self.read().await;
        match chunk {
            Ok(Some(_)) => {}
            Ok(None) => {
                self.done = true;
                self.window = None;
            }
            Err(_) => self.window = None,
        }
        chunk
    }

    async fn read(&mut self) -> Result<Option<bytes::Bytes>, ReadError> {
        let wait = self.client.timeout().unwrap_or(REPLY_TIMEOUT);
        loop {
            let window = match &mut self.window {
                Some(window) => window,
                None => {
                    let window = self.request().await?;
                    self.window.insert(window)
                }
            };
            let message = tokio::time::timeout(wait, window.messages.next())
                .await
                .map_err(|_| ReadError::Failed("the answer timed out".into()))?
                .ok_or_else(|| ReadError::Failed("the connection closed".into()))?;
            match (reply(&message)?, window.started) {
                (Reply::Chunk(seq), _) => {
                    window.started = true;
                    self.advance(seq)?;
                    return Ok(Some(message.payload));
                }
                (Reply::Single(seq), false) => {
                    self.window = None;
                    self.advance(seq)?;
                    return Ok(Some(message.payload));
                }
                (Reply::WindowEnd(0), true) | (Reply::End, false) => return Ok(None),
                (Reply::WindowEnd(_), true) => self.window = None,
                (Reply::Missing, false) => return Err(ReadError::Missing),
                (reply, _) => {
                    return Err(ReadError::Failed(format!("an unexpected reply: {reply:?}")));
                }
            }
        }
    }

    async fn request(&self) -> Result<Window, ReadError> {
        let failed = |e: &dyn std::fmt::Display| ReadError::Failed(e.to_string());
        let inbox = self.client.new_inbox();
        let request = serde_json::to_vec(&ReadRequest {
            name: self.name.clone(),
            after: self.after,
            batch: Some(WINDOW_CHUNKS),
            max_bytes: Some(WINDOW_BYTES),
            inbox: Some(inbox.clone()),
        })
        .map_err(|e| failed(&e))?;
        let messages = self
            .client
            .subscribe(inbox.clone())
            .await
            .map_err(|e| failed(&e))?;
        self.client
            .publish_with_reply(self.subject.clone(), inbox, request.into())
            .await
            .map_err(|e| failed(&e))?;
        Ok(Window {
            messages,
            started: false,
        })
    }

    /// Moves past the chunk at `seq`. Chunks come in stream order, so a repeated one would corrupt the object.
    fn advance(&mut self, seq: u64) -> Result<(), ReadError> {
        if seq <= self.after {
            return Err(ReadError::Failed("a chunk out of order".into()));
        }
        self.after = seq;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chunk_over_the_bus_carries_its_sequence_and_the_end_is_empty() {
        for bytes in [&b"\0dump\xff"[..], b""] {
            let chunk = BusChunk {
                seq: u64::MAX - 7,
                bytes: Bytes::from_static(bytes),
            };
            let read = BusChunk::decode(&BusChunk::encode(Some(&chunk)));
            assert_eq!(read, Ok(Some(chunk)));
        }
        assert_eq!(BusChunk::decode(&BusChunk::encode(None)), Ok(None));
        assert!(BusChunk::decode(&Bytes::from_static(b"short")).is_err());
    }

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

    #[test]
    fn a_read_request_carries_its_window_only_when_set() {
        let single = r#"{"name":"dump","after":7}"#;
        let request = ReadRequest {
            name: "dump".into(),
            after: 7,
            batch: None,
            max_bytes: None,
            inbox: None,
        };
        assert_eq!(serde_json::to_string(&request).unwrap(), single);
        assert_eq!(
            serde_json::from_str::<ReadRequest>(single).unwrap(),
            request
        );
        let window = ReadRequest {
            batch: Some(8),
            max_bytes: Some(4_194_304),
            ..request
        };
        let json = serde_json::to_string(&window).unwrap();
        assert_eq!(
            json,
            r#"{"name":"dump","after":7,"batch":8,"max_bytes":4194304}"#
        );
        assert_eq!(serde_json::from_str::<ReadRequest>(&json).unwrap(), window);
        let addressed = ReadRequest {
            inbox: Some("_INBOX.n1.x".into()),
            ..window
        };
        let json = serde_json::to_string(&addressed).unwrap();
        assert_eq!(
            json,
            r#"{"name":"dump","after":7,"batch":8,"max_bytes":4194304,"inbox":"_INBOX.n1.x"}"#
        );
        assert_eq!(
            serde_json::from_str::<ReadRequest>(&json).unwrap(),
            addressed
        );
    }

    #[test]
    fn each_reply_reads_as_what_its_sender_meant() {
        let read = |status: Option<u16>, headers: &[(&str, &str)]| {
            let mut map = HeaderMap::new();
            for (name, value) in headers {
                map.insert(*name, *value);
            }
            reply(&async_nats::Message {
                subject: "_INBOX.n1.x".into(),
                reply: None,
                payload: bytes::Bytes::new(),
                headers: Some(map),
                status: status.map(|s| async_nats::StatusCode::from_u16(s).unwrap()),
                description: None,
                length: 0,
            })
        };
        let pending = |n| [(NATS_NUM_PENDING, n)];
        assert_eq!(read(None, &[(NATS_SEQUENCE, "9")]), Ok(Reply::Chunk(9)));
        assert_eq!(read(Some(204), &pending("0")), Ok(Reply::WindowEnd(0)));
        assert_eq!(read(Some(204), &pending("12")), Ok(Reply::WindowEnd(12)));
        assert_eq!(read(Some(404), &[]), Ok(Reply::End));
        assert_eq!(read(None, &[(SEQ_HEADER, "9")]), Ok(Reply::Single(9)));
        assert_eq!(read(None, &[(STATUS_HEADER, END)]), Ok(Reply::End));
        assert_eq!(read(None, &[(STATUS_HEADER, MISSING)]), Ok(Reply::Missing));
        for failed in [
            read(None, &[(STATUS_HEADER, FAILED)]),
            read(None, &[]),
            read(None, &[(NATS_SEQUENCE, "x")]),
            read(None, &[(SEQ_HEADER, "x")]),
            read(Some(204), &[]),
            read(Some(408), &[]),
            read(Some(503), &[]),
        ] {
            assert!(matches!(failed, Err(ReadError::Failed(_))), "{failed:?}");
        }
    }

    /// The node's client; a silent relay fails a read after a second.
    async fn node(nats: &test_nats::DisposableNats) -> async_nats::Client {
        async_nats::ConnectOptions::new()
            .custom_inbox_prefix(crate::subject::inbox("n1"))
            .request_timeout(Some(Duration::from_secs(1)))
            .connect(&nats.url)
            .await
            .unwrap()
    }

    /// The read request as a Hub from before `inbox` knows it.
    #[derive(Deserialize)]
    struct ReplyOnlyRequest {
        name: String,
        after: u64,
        batch: Option<u32>,
        max_bytes: Option<u64>,
    }

    /// Answers node `n1`'s read requests with `answer`, which gets each request and its reply subject.
    async fn relay<R: serde::de::DeserializeOwned + Send, F: Future<Output = ()> + Send>(
        client: &async_nats::Client,
        answer: impl Fn(async_nats::Client, R, async_nats::Subject) -> F + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let mut requests = client
            .subscribe(crate::subject::object_read("orbit", "n1"))
            .await
            .unwrap();
        // A flush only writes the subscription out. This answer comes after the server took it, so a request on another
        // connection finds the relay.
        client.request("nobody", "".into()).await.unwrap_err();
        let client = client.clone();
        tokio::spawn(async move {
            while let Some(message) = requests.next().await {
                let request = serde_json::from_slice(&message.payload).unwrap();
                answer(client.clone(), request, message.reply.unwrap()).await;
            }
        })
    }

    async fn send(client: &async_nats::Client, to: async_nats::Subject, header: (&str, &str)) {
        let mut headers = HeaderMap::new();
        headers.insert(header.0, header.1);
        client
            .publish_with_headers(to, headers, "chunk".into())
            .await
            .unwrap();
    }

    fn reader(client: &async_nats::Client, name: &str) -> Reader {
        Reader::new(client.clone(), "orbit", "n1", name)
    }

    async fn read_all(mut reader: Reader) -> Result<Vec<u8>, ReadError> {
        let mut out = Vec::new();
        while let Some(chunk) = reader.next().await? {
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    /// Against `nats-server`'s own direct get answers: an object of several windows arrives whole with one request per
    /// window, a missing object is an error, and an empty object or a cursor past the end is a clean end. The relay is
    /// one from before `inbox`: it ignores the member and has the chunks sent to the reply subject.
    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_reader_pages_through_windows_and_tells_missing_from_ended() {
        use async_nats::jetstream::object_store::{Config, ObjectMetadata};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let nats = test_nats::DisposableNats::start().await;
        let hub = async_nats::connect(&nats.url).await.unwrap();
        let bucket = in_bucket("orbit", "n1");
        let store = async_nats::jetstream::new(hub.clone())
            .create_object_store(Config {
                bucket: bucket.clone(),
                ..Default::default()
            })
            .await
            .unwrap();
        let data: Vec<u8> = (0..10_000_000u32).map(|i| (i % 251) as u8).collect();
        let large = ObjectMetadata {
            name: "large".into(),
            chunk_size: Some(512 * 1024),
            ..Default::default()
        };
        store.put(large, &mut &data[..]).await.unwrap();
        store.put("empty", &mut &[][..]).await.unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let seen = requests.clone();
        relay(&hub, move |client, request: ReplyOnlyRequest, inbox| {
            let (store, bucket) = (store.clone(), bucket.clone());
            seen.fetch_add(1, Ordering::Relaxed);
            async move {
                let Ok(info) = store.info(&request.name).await else {
                    return send(&client, inbox, (STATUS_HEADER, MISSING)).await;
                };
                let Some(seq) = request.after.checked_add(1) else {
                    return send(&client, inbox, (STATUS_HEADER, END)).await;
                };
                let get = serde_json::json!({
                    "batch": request.batch, "max_bytes": request.max_bytes, "seq": seq,
                    "next_by_subj": chunk_subject(&bucket, &info.nuid),
                });
                client
                    .publish_with_reply(
                        format!("$JS.API.DIRECT.GET.OBJ_{bucket}"),
                        inbox,
                        get.to_string().into(),
                    )
                    .await
                    .unwrap();
            }
        })
        .await;

        let client = node(&nats).await;
        let mut large = reader(&client, "large");
        let mut read = Vec::new();
        while let Some(chunk) = large.next().await.unwrap() {
            read.extend_from_slice(&chunk);
        }
        assert!(read == data, "read {} of {}", read.len(), data.len());
        // 20 chunks, 8 to a window.
        assert_eq!(requests.load(Ordering::Relaxed), 3);
        assert_eq!(large.next().await, Ok(None));
        assert_eq!(requests.load(Ordering::Relaxed), 3);

        assert_eq!(
            read_all(reader(&client, "absent")).await,
            Err(ReadError::Missing)
        );
        assert_eq!(read_all(reader(&client, "empty")).await, Ok(vec![]));
        for after in [large.after, u64::MAX] {
            let mut past = reader(&client, "large");
            past.after = after;
            assert_eq!(past.next().await, Ok(None), "after {after}");
        }
    }

    /// A window that stops before its `204 EOB` is a failure, never the end of the object: the relay goes silent, the
    /// server goes away, the subscription closes, or nobody serves the relay.
    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_window_cut_short_fails_the_read() {
        let nats = test_nats::DisposableNats::start().await;
        let client = node(&nats).await;
        let failed = |read| {
            assert!(matches!(read, Err(ReadError::Failed(_))), "{read:?}");
        };
        failed(reader(&client, "dump").next().await);

        let hub = async_nats::connect(&nats.url).await.unwrap();
        relay(&hub, |client, request: ReadRequest, inbox| async move {
            // The reader names the inbox it listens on.
            assert_eq!(request.inbox.as_deref(), Some(inbox.as_str()));
            send(&client, inbox, (NATS_SEQUENCE, "3")).await;
        })
        .await;
        let mut silent = reader(&client, "dump");
        assert!(silent.next().await.unwrap().is_some());
        failed(silent.next().await);

        let closing = node(&nats).await;
        let mut closed = reader(&closing, "dump");
        assert!(closed.next().await.unwrap().is_some());
        closing.drain().await.unwrap();
        failed(closed.next().await);

        let mut cut = reader(&client, "dump");
        assert!(cut.next().await.unwrap().is_some());
        drop(nats);
        failed(cut.next().await);
    }

    /// A Hub that knows no windows ignores them and answers each request with one chunk or a status.
    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_reader_takes_single_chunks_from_an_older_hub() {
        let nats = test_nats::DisposableNats::start().await;
        let hub = async_nats::connect(&nats.url).await.unwrap();
        relay(
            &hub,
            |client, request: ReplyOnlyRequest, inbox| async move {
                let header = match (request.name.as_str(), request.after) {
                    ("dump", 0) => (SEQ_HEADER, "4"),
                    ("dump", 4) => (SEQ_HEADER, "6"),
                    ("dump", 6) | ("empty", 0) => (STATUS_HEADER, END),
                    ("broken", 0) => (STATUS_HEADER, FAILED),
                    _ => (STATUS_HEADER, MISSING),
                };
                send(&client, inbox, header).await;
            },
        )
        .await;
        let client = node(&nats).await;
        assert_eq!(
            read_all(reader(&client, "dump")).await.unwrap(),
            b"chunkchunk"
        );
        assert_eq!(read_all(reader(&client, "empty")).await, Ok(vec![]));
        assert_eq!(
            read_all(reader(&client, "absent")).await,
            Err(ReadError::Missing)
        );
        assert!(matches!(
            read_all(reader(&client, "broken")).await,
            Err(ReadError::Failed(_))
        ));
    }
}
