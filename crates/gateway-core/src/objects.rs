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

use async_nats::jetstream::{
    self,
    object_store::{Config, ObjectStore},
};
use async_nats::{HeaderMap, Message};
use futures::StreamExt as _;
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

/// The node's publish-scoped Core NATS relay for object chunks and GitHub credentials.
pub async fn serve_node_requests(state: AppState, credentials: Credentials) -> anyhow::Result<()> {
    let requests = node_requests(&state.nats, &state.subject_prefix).await?;
    relay(
        state.nats,
        &state.subject_prefix,
        Some((&state.github_api, credentials)),
        requests,
    )
    .await
}

pub async fn node_requests(
    nats: &async_nats::Client,
    prefix: &str,
) -> anyhow::Result<async_nats::Subscriber> {
    Ok(nats.subscribe(subject::object_read_all(prefix)).await?)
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
    requests: async_nats::Subscriber,
) -> anyhow::Result<()> {
    requests
        .for_each_concurrent(RELAY_CONCURRENCY, |msg| {
            let nats = nats.clone();
            async move {
                if let Some((reply, headers, payload)) = answer(&nats, prefix, github, &msg).await
                    && let Err(err) = nats.publish_with_headers(reply, headers, payload).await
                {
                    tracing::warn!(%err, "answer a node relay request");
                }
            }
        })
        .await;
    anyhow::bail!("node relay subscription ended")
}

/// The answer to one relay request, or None when it gets none: a subject that names no node, or a reply subject
/// outside the node's own inbox. The Gateway may publish anywhere, so it never lets a node choose where the bytes go.
pub async fn answer(
    nats: &async_nats::Client,
    prefix: &str,
    github: Option<(&str, Credentials)>,
    msg: &Message,
) -> Option<(async_nats::Subject, HeaderMap, axum::body::Bytes)> {
    let node = subject::object_read_node(prefix, &msg.subject)?;
    let reply = msg.reply.clone()?;
    if !subject::own_inbox(node, &reply) {
        tracing::warn!(
            node,
            "node relay request with a reply subject outside the node's inbox"
        );
        return None;
    }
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
        let payload = serde_json::to_vec(&response).ok()?.into();
        return Some((reply, headers, payload));
    }
    let status = |s: &str| {
        let mut h = HeaderMap::new();
        h.insert(object::STATUS_HEADER, s);
        Some((reply.clone(), h, axum::body::Bytes::new()))
    };
    let Ok(request) = serde_json::from_slice::<object::ReadRequest>(&msg.payload) else {
        return status(object::FAILED);
    };
    match read_chunk(nats, prefix, node, &request).await {
        Ok(Some((seq, payload))) => {
            let mut h = HeaderMap::new();
            h.insert(object::SEQ_HEADER, seq.to_string().as_str());
            Some((reply, h, payload))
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
    match stream
        .direct_get_next_for_subject(
            format!("$O.{name}.C.{}", info.nuid),
            Some(request.after + 1),
        )
        .await
    {
        Ok(message) => Ok(Some((message.sequence, message.payload))),
        Err(e) if e.kind() == jetstream::stream::DirectGetErrorKind::NotFound => Ok(None),
        Err(_) => Err(Missing),
    }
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
    fn the_relay_answers_only_on_the_nodes_own_inbox() {
        assert!(subject::own_inbox("a", "_INBOX.a.x1y2"));
        assert!(!subject::own_inbox("a", "_INBOX.a"));
        assert!(!subject::own_inbox("a", "_INBOX.a."));
        assert!(!subject::own_inbox("a", "_INBOX.ab.x1"));
        assert!(!subject::own_inbox("a", "_INBOX.b.x1"));
        assert!(!subject::own_inbox("a", "omega.agent.b.orders"));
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
