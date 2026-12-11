//! Objects between the Gateway and the nodes ([`orbit_proto::object`]). The Gateway makes every bucket and is the only
//! one that moves an object from one bucket to another:
//!
//! - a node writes its Instance exports into its own out-bucket, publish only;
//! - the Gateway checks such an object and copies it into the receiving node's in-bucket ([`hand_over`]);
//! - a node reads its in-bucket only through the object relay ([`serve_node_requests`]), which answers on the node's own inbox.
//!
//! `instance.transfer` hands the source's export to the destination; a seed archive goes from the Gateway's
//! `<prefix>-seed-archives` bucket to the node that creates the default; `database:import` puts the dump straight into
//! the server node's in-bucket. No node can read another node's objects, make or change a bucket, or have stored bytes
//! sent to a subject of its choosing.

use std::time::Duration;

use crate::node_requests::{NodeRequest, NodeRequests};
use async_nats::HeaderMap;
use async_nats::jetstream::{
    self,
    object_store::{Config, ObjectStore},
};
use orbit_proto::{github_credentials, object, subject};

use crate::AppState;

/// An object nobody took leaves its bucket after a day (an abandoned transfer, a Gateway that stopped mid-import).
pub const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// The chunk size of the objects the Gateway writes: one relay answer each, under NATS's default 1 MiB payload limit.
const CHUNK: usize = 512 * 1024;

/// How many relay requests the Gateway answers at once.
const RELAY_CONCURRENCY: usize = 16;

/// `<prefix>-seed-archives`: the Gateway's own bucket for uploaded seed archives. No node may use it.
pub fn seed_archive_bucket(prefix: &str) -> String {
    format!("{prefix}-seed-archives")
}

/// The bucket `name`, made when it does not exist yet. Only the Gateway makes buckets.
pub async fn bucket(client: &async_nats::Client, name: String) -> Result<ObjectStore, String> {
    let js = jetstream::new(client.clone());
    if let Ok(store) = js.get_object_store(&name).await {
        return Ok(store);
    }
    js.create_object_store(Config {
        bucket: name.clone(),
        description: Some("Orbit objects on their way to or from a node".into()),
        max_age: MAX_AGE,
        ..Default::default()
    })
    .await
    .map_err(|e| format!("object bucket {name}: {e}"))
}

/// Makes node `node`'s out-bucket when it does not exist yet, so the node can write into it.
pub async fn ensure_out_bucket(state: &AppState, node: &str) -> Result<(), String> {
    #[cfg(any(test, feature = "test-fixtures"))]
    if state.bus.agent().is_some() {
        return Ok(());
    }
    bucket(&state.nats, object::out_bucket(&state.subject_prefix, node))
        .await
        .map(drop)
}

/// Stores an upload in the Gateway's seed archive bucket.
pub async fn put_seed_archive(
    state: &AppState,
    name: &str,
    data: &mut (impl tokio::io::AsyncRead + Unpin),
) -> Result<(), String> {
    let source = seed_archive_bucket(&state.subject_prefix);
    #[cfg(any(test, feature = "test-fixtures"))]
    if let Some(agent) = state.bus.agent() {
        let bytes = tokio::io::copy(data, &mut tokio::io::sink())
            .await
            .map_err(|error| error.to_string())?;
        agent.object_moved(format!("{source}: {name} ({bytes} bytes)"));
        return Ok(());
    }
    let store = bucket(&state.nats, source).await?;
    put(&store, name, data).await
}

/// Stores `data` as object `name` in node `node`'s in-bucket, in chunks the relay answers one by one.
pub async fn put_for_node(
    state: &AppState,
    node: &str,
    name: &str,
    data: &mut (impl tokio::io::AsyncRead + Unpin),
) -> Result<(), String> {
    put_in(&state.nats, &state.subject_prefix, node, name, data).await
}

pub async fn put_in(
    nats: &async_nats::Client,
    prefix: &str,
    node: &str,
    name: &str,
    data: &mut (impl tokio::io::AsyncRead + Unpin),
) -> Result<(), String> {
    let store = bucket(nats, object::in_bucket(prefix, node)).await?;
    put(&store, name, data).await
}

async fn put(
    store: &ObjectStore,
    name: &str,
    data: &mut (impl tokio::io::AsyncRead + Unpin),
) -> Result<(), String> {
    let meta = jetstream::object_store::ObjectMetadata {
        name: name.to_owned(),
        chunk_size: Some(CHUNK),
        ..Default::default()
    };
    if let Err(e) = store.put(meta, data).await {
        drop_object(store, name).await;
        return Err(format!("store object {name}: {e}"));
    }
    Ok(())
}

/// Where an object comes from: a node's out-bucket, or the Gateway's seed archive bucket.
#[derive(Debug, Clone, Copy)]
pub enum Source<'a> {
    Out(&'a str),
    SeedArchives,
}

/// Where an object is: a node's in- or out-bucket, or the Gateway's seed archive bucket.
#[derive(Debug, Clone, Copy)]
pub enum Place<'a> {
    In(&'a str),
    Out(&'a str),
    SeedArchives,
}

impl Place<'_> {
    fn bucket(self, prefix: &str) -> String {
        match self {
            Self::In(node) => object::in_bucket(prefix, node),
            Self::Out(node) => object::out_bucket(prefix, node),
            Self::SeedArchives => seed_archive_bucket(prefix),
        }
    }
}

/// Copies object `name` into node `to`'s in-bucket. An object from a node's out-bucket is checked first
/// ([`written_by_node`]) and leaves the out-bucket once copied; a seed archive stays until [`delete`] takes it.
pub async fn hand_over(
    state: &AppState,
    from: Source<'_>,
    to: &str,
    name: &str,
) -> Result<(), String> {
    let place = match from {
        Source::Out(node) => Place::Out(node),
        Source::SeedArchives => Place::SeedArchives,
    };
    let source = place.bucket(&state.subject_prefix);
    // Tests: the fake agent stands in for the object store.
    #[cfg(any(test, feature = "test-fixtures"))]
    if let Some(agent) = state.bus.agent() {
        let target = object::in_bucket(&state.subject_prefix, to);
        agent.object_moved(format!("{source} -> {target}: {name}"));
        return Ok(());
    }
    let from_store = bucket(&state.nats, source.clone()).await?;
    let check = matches!(from, Source::Out(_));
    copy_to_node(
        &state.nats,
        &state.subject_prefix,
        &from_store,
        check,
        &source,
        to,
        name,
    )
    .await?;
    if matches!(from, Source::Out(_)) {
        drop_object(&from_store, name).await;
    }
    Ok(())
}

/// An export's size and lowercase hexadecimal SHA-256, as the node that wrote it reported them.
#[derive(Debug, Clone, Copy)]
pub struct Expected<'a> {
    pub bytes: u64,
    pub sha256: &'a str,
}

/// Copies node `from`'s export `name` into node `to`'s in-bucket and leaves it in `from`'s out-bucket: the caller
/// deletes it ([`delete`]) only once it durably recorded the copy, so a Gateway restart between the copy and that record
/// still finds the export. An object already in `to`'s in-bucket with the expected size and digest is the copy an
/// interrupted run made: it stays and nothing is copied again. The source must match `expected` too, and so must the
/// copy once written.
pub async fn copy_export(
    state: &AppState,
    from: &str,
    to: &str,
    name: &str,
    expected: Expected<'_>,
) -> Result<(), String> {
    let source = object::out_bucket(&state.subject_prefix, from);
    let target = object::in_bucket(&state.subject_prefix, to);
    // Tests: the fake agent stands in for the object store.
    #[cfg(any(test, feature = "test-fixtures"))]
    if let Some(agent) = state.bus.agent() {
        agent.object_moved(format!("{source} -> {target} (kept): {name}"));
        return Ok(());
    }
    let target_store = bucket(&state.nats, target.clone()).await?;
    if let Ok(info) = target_store.info(name).await
        && holds_expected(&info, name, expected)
    {
        return Ok(());
    }
    let from_store = bucket(&state.nats, source.clone()).await?;
    let info = from_store
        .info(name)
        .await
        .map_err(|e| format!("read object {name}: {e}"))?;
    written_by_node(&info, &source, name)?;
    if !holds_expected(&info, name, expected) {
        return Err(format!(
            "object.refused: {name} in {source} is not the export the node reported"
        ));
    }
    copy_to_node(
        &state.nats,
        &state.subject_prefix,
        &from_store,
        false,
        &source,
        to,
        name,
    )
    .await?;
    let copied = target_store
        .info(name)
        .await
        .map_err(|e| format!("read object {name} in {target}: {e}"))?;
    if !holds_expected(&copied, name, expected) {
        drop_object(&target_store, name).await;
        return Err(format!(
            "the copy of {name} in {target} does not match the export the node reported"
        ));
    }
    Ok(())
}

/// Whether `info` describes a whole, plain object `name` of the expected size and SHA-256.
fn holds_expected(
    info: &jetstream::object_store::ObjectInfo,
    name: &str,
    expected: Expected<'_>,
) -> bool {
    use base64::Engine as _;
    use std::fmt::Write as _;

    let link = info.options.as_ref().is_some_and(|o| o.link.is_some());
    if info.deleted || link || info.name != name || info.size as u64 != expected.bytes {
        return false;
    }
    let Some(raw) = info
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("SHA-256="))
        .and_then(|d| base64::engine::general_purpose::URL_SAFE.decode(d).ok())
    else {
        return false;
    };
    let mut hex = String::with_capacity(raw.len() * 2);
    for byte in raw {
        let _ = write!(hex, "{byte:02x}");
    }
    hex == expected.sha256
}

/// Copies object `name` from `from` (the bucket `source`) into node `to`'s in-bucket; `check` the metadata first when a
/// node wrote it.
pub async fn copy_to_node(
    nats: &async_nats::Client,
    prefix: &str,
    from: &ObjectStore,
    check: bool,
    source: &str,
    to: &str,
    name: &str,
) -> Result<(), String> {
    if check {
        let info = from
            .info(name)
            .await
            .map_err(|e| format!("read object {name}: {e}"))?;
        written_by_node(&info, source, name)?;
    }
    let mut reader = from
        .get(name)
        .await
        .map_err(|e| format!("read object {name}: {e}"))?;
    put_in(nats, prefix, to, name, &mut reader).await
}

/// Takes one bounded object from the authenticated source node's out-bucket.
pub async fn take_node_object(
    state: &AppState,
    node: &str,
    name: &str,
    limit: u64,
) -> Result<Vec<u8>, String> {
    use tokio::io::AsyncReadExt as _;

    let source = object::out_bucket(&state.subject_prefix, node);
    let store = bucket(&state.nats, source.clone()).await?;
    let info = store.info(name).await.map_err(|error| error.to_string())?;
    written_by_node(&info, &source, name)?;
    let result = async {
        if info.size as u64 > limit {
            return Err("The node's object exceeds the transfer limit.".into());
        }
        let mut bytes = Vec::new();
        let reader = store.get(name).await.map_err(|error| error.to_string())?;
        reader
            .take(limit + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|error| error.to_string())?;
        if bytes.len() != info.size {
            return Err("The node's object does not match the recorded size.".into());
        }
        Ok(bytes)
    }
    .await;
    drop_object(&store, name).await;
    result
}

/// Whether the metadata a node wrote names exactly its own object: a node writes the metadata itself, and the object
/// store client follows the bucket, chunk subject and link it names. A link or another bucket would have the Gateway
/// read an object the node may not read.
fn written_by_node(
    info: &jetstream::object_store::ObjectInfo,
    bucket: &str,
    name: &str,
) -> Result<(), String> {
    let link = info.options.as_ref().is_some_and(|o| o.link.is_some());
    if info.name != name || info.bucket != bucket || info.nuid != name || link || info.deleted {
        return Err(format!(
            "object.refused: the metadata of {name} in {bucket} names another object"
        ));
    }
    Ok(())
}

/// Deletes object `name` from `place`; a failure is only logged, as the object leaves after [`MAX_AGE`] anyway.
pub async fn delete(state: &AppState, place: Place<'_>, name: &str) {
    let source = place.bucket(&state.subject_prefix);
    #[cfg(any(test, feature = "test-fixtures"))]
    if let Some(agent) = state.bus.agent() {
        agent.object_moved(format!("{source} -> deleted: {name}"));
        return;
    }
    match bucket(&state.nats, source).await {
        Ok(store) => drop_object(&store, name).await,
        Err(err) => {
            tracing::warn!(%err, object = name, "object delete failed; it expires in a day");
        }
    }
}

async fn drop_object(store: &ObjectStore, name: &str) {
    if let Err(err) = store.delete(name).await {
        tracing::warn!(%err, object = name, "object delete failed; it expires in a day");
    }
}

/// The node's publish-scoped Core NATS relay for object chunks and GitHub credentials, on the subscription
/// [`node_requests`] made.
pub async fn serve_node_requests(
    state: AppState,
    credentials: Credentials,
    requests: NodeRequests,
) -> anyhow::Result<()> {
    relay(
        state.nats.clone(),
        &state.subject_prefix,
        Some((&state.github_api, credentials)),
        requests,
    )
    .await
}

pub async fn node_requests(
    nats: &async_nats::Client,
    prefix: &str,
) -> anyhow::Result<NodeRequests> {
    NodeRequests::subscribe(nats, subject::object_read_all(prefix)).await
}

#[cfg(any(test, feature = "test-fixtures"))]
pub async fn serve(nats: async_nats::Client, prefix: String) -> anyhow::Result<()> {
    let requests = node_requests(&nats, &prefix).await?;
    relay(nats, &prefix, None, requests).await
}

pub async fn relay(
    nats: async_nats::Client,
    prefix: &str,
    github: Option<(&str, Credentials)>,
    mut requests: NodeRequests,
) -> anyhow::Result<()> {
    let nats = &nats;
    requests
        .serve(RELAY_CONCURRENCY, |request| async move {
            let (headers, payload) = answer(nats, prefix, github, &request).await?;
            request.reply.with_headers(headers, payload).await
        })
        .await;
    anyhow::bail!("node relay subscription ended")
}

/// The headers and bytes for a validated relay request.
pub async fn answer(
    nats: &async_nats::Client,
    prefix: &str,
    github: Option<(&str, Credentials)>,
    msg: &NodeRequest,
) -> anyhow::Result<(HeaderMap, axum::body::Bytes)> {
    let node = &msg.node;
    if let Some(version) = msg
        .headers
        .as_ref()
        .and_then(|headers| headers.get(github_credentials::REQUEST_HEADER))
    {
        let response = match (
            github,
            version.as_str() == github_credentials::VERSION,
            serde_json::from_slice::<github_credentials::Request>(&msg.payload),
        ) {
            (Some((api, credentials)), true, Ok(request)) => credentials(api, node, request).await,
            _ => github_credentials::Reply::Unavailable,
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            github_credentials::REQUEST_HEADER,
            github_credentials::VERSION,
        );
        let payload = serde_json::to_vec(&response)?.into();
        return Ok((headers, payload));
    }
    let status = |s: &str| {
        let mut h = HeaderMap::new();
        h.insert(object::STATUS_HEADER, s);
        Ok((h, axum::body::Bytes::new()))
    };
    let Ok(request) = serde_json::from_slice::<object::ReadRequest>(&msg.payload) else {
        return status(object::FAILED);
    };
    match read_chunk(nats, prefix, node, &request).await {
        Ok(Some((seq, payload))) => {
            let mut h = HeaderMap::new();
            h.insert(object::SEQ_HEADER, seq.to_string().as_str());
            Ok((h, payload))
        }
        Ok(None) => status(object::END),
        Err(Missing) => status(object::MISSING),
    }
}

struct Missing;

/// The first chunk of object `request.name` in node `node`'s in-bucket stored after `request.after`, with its stream
/// sequence; None past the last chunk.
async fn read_chunk(
    nats: &async_nats::Client,
    prefix: &str,
    node: &str,
    request: &object::ReadRequest,
) -> Result<Option<(u64, axum::body::Bytes)>, Missing> {
    let name = object::in_bucket(prefix, node);
    let js = jetstream::new(nats.clone());
    let store = js.get_object_store(&name).await.map_err(|_| Missing)?;
    let info = store.info(&request.name).await.map_err(|_| Missing)?;
    if info.deleted || info.options.as_ref().is_some_and(|o| o.link.is_some()) {
        return Err(Missing);
    }
    let stream = js
        .get_stream(format!("OBJ_{name}"))
        .await
        .map_err(|_| Missing)?;
    // No stream sequence follows `u64::MAX`: the read is past the last chunk, never back at the first.
    let Some(from) = first_after(request.after) else {
        return Ok(None);
    };
    match stream
        .direct_get_next_for_subject(format!("$O.{name}.C.{}", info.nuid), Some(from))
        .await
    {
        Ok(message) => Ok(Some((message.sequence, message.payload))),
        Err(e) if e.kind() == jetstream::stream::DirectGetErrorKind::NotFound => Ok(None),
        Err(_) => Err(Missing),
    }
}

/// The first stream sequence a chunk read after `after` starts from; none past the last possible sequence.
fn first_after(after: u64) -> Option<u64> {
    after.checked_add(1)
}

pub type Credentials = for<'a> fn(
    &'a str,
    &'a str,
    github_credentials::Request,
) -> futures::future::BoxFuture<'a, github_credentials::Reply>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chunk_read_after_the_last_sequence_ends_instead_of_wrapping() {
        assert_eq!(first_after(0), Some(1));
        assert_eq!(first_after(41), Some(42));
        assert_eq!(first_after(u64::MAX), None);
    }

    #[test]
    fn the_relay_answers_only_on_the_nodes_own_inbox() {
        assert!(subject::own_inbox("a", "_INBOX.a.x1y2"));
        assert!(!subject::own_inbox("a", "_INBOX.a"));
        assert!(!subject::own_inbox("a", "_INBOX.a."));
        assert!(!subject::own_inbox("a", "_INBOX.ab.x1"));
        assert!(!subject::own_inbox("a", "_INBOX.b.x1"));
        assert!(!subject::own_inbox("a", "omega.agent.b.orders"));
    }

    #[test]
    fn a_resumed_copy_keeps_only_an_object_of_the_expected_size_and_digest() {
        use base64::Engine as _;
        use sha2::Digest as _;

        let bytes = b"export";
        let sha = sha2::Sha256::digest(bytes);
        let hex: String = sha.iter().map(|b| format!("{b:02x}")).collect();
        let digest = format!(
            "SHA-256={}",
            base64::engine::general_purpose::URL_SAFE.encode(sha)
        );
        let info = |v: serde_json::Value| {
            serde_json::from_value::<jetstream::object_store::ObjectInfo>(v).unwrap()
        };
        let whole = serde_json::json!({"name": "t1", "bucket": "omega-in-b", "nuid": "N1",
            "size": bytes.len(), "chunks": 1, "digest": digest});
        let expected = Expected {
            bytes: bytes.len() as u64,
            sha256: &hex,
        };
        assert!(holds_expected(&info(whole.clone()), "t1", expected));
        for (key, value) in [
            ("size", serde_json::json!(bytes.len() - 1)),
            ("digest", serde_json::json!("SHA-256=AAAA")),
            ("digest", serde_json::Value::Null),
            ("name", serde_json::json!("t2")),
            ("deleted", serde_json::json!(true)),
            (
                "options",
                serde_json::json!({"link": {"bucket": "omega-in-c", "name": "t1"}}),
            ),
        ] {
            let mut other = whole.clone();
            other[key] = value;
            assert!(!holds_expected(&info(other), "t1", expected), "{key}");
        }
        let other_sha = "0".repeat(64);
        assert!(!holds_expected(
            &info(whole),
            "t1",
            Expected {
                sha256: &other_sha,
                ..expected
            }
        ));
    }

    #[test]
    fn metadata_a_node_wrote_must_name_its_own_object() {
        let info = |v: serde_json::Value| {
            serde_json::from_value::<jetstream::object_store::ObjectInfo>(v).unwrap()
        };
        let own = serde_json::json!({"name": "op-00000001", "bucket": "omega-out-a",
            "nuid": "op-00000001", "size": 3, "chunks": 1});
        assert!(written_by_node(&info(own.clone()), "omega-out-a", "op-00000001").is_ok());
        for (key, value) in [
            ("bucket", serde_json::json!("omega-in-b")),
            ("nuid", serde_json::json!("ABCDEF")),
            ("name", serde_json::json!("op-00000002")),
            ("deleted", serde_json::json!(true)),
            (
                "options",
                serde_json::json!({"link": {"bucket": "omega-in-b", "name": "dump.sql"}}),
            ),
        ] {
            let mut other = own.clone();
            other[key] = value;
            assert!(
                written_by_node(&info(other), "omega-out-a", "op-00000001").is_err(),
                "{key}"
            );
        }
    }
}
