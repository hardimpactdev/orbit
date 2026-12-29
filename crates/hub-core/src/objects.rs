//! Objects between the Hub and the nodes ([`orbit_proto::object`]). The Hub makes every bucket and is the only
//! one that moves an object from one bucket to another:
//!
//! - a node writes its Instance exports into its own out-bucket, publish only;
//! - the Hub checks such an object and copies it into the receiving node's in-bucket ([`hand_over`]);
//! - a node reads its in-bucket only through the object relay ([`serve_node_requests`]), which checks each request and
//!   has `nats-server` send a window of chunks to the node's own inbox, so no chunk passes through the Hub.
//!
//! `instance.transfer` hands the source's export to the destination; a seed archive goes from the Hub's
//! `<prefix>-seed-archives` bucket to the node that creates the default; `database:import` puts the dump straight into
//! the server node's in-bucket. No node can read another node's objects, make or change a bucket, or have stored bytes
//! sent to a subject of its choosing.
//!
//! These buckets carry what the bulk lane cannot yet: transfers with a node that is not ready for it
//! ([`crate::bulk::carrier`]). The others move through the Hub's file store ([`artifacts`]) or between the two nodes. The
//! relay's subject also takes a node's requests for the lane's certificates and tickets ([`crate::bulk`]).
//!
//! What the relay answers over NATS, the Hub also answers over the message bus ([`answer_nodes`]).
//!
//! An uploaded seed archive waits in the file store until its create names the node ([`hand_over_seed`]). One that an
//! earlier Hub release put into `<prefix>-seed-archives` is still handed over from there.

pub mod artifacts;
pub mod screenshots;

use std::time::Duration;

use crate::node_requests::{NodeReply, NodeRequest, NodeRequests};
use async_nats::HeaderMap;
use async_nats::jetstream::{
    self,
    object_store::{Config, ObjectStore},
};
use orbit_bus_proto::Refusal;
use orbit_proto::bulk::ObjectRequest;
use orbit_proto::{ask, github_credentials, object, subject};

use crate::AppState;
use crate::asks::{self, Failure};
use crate::bulk::{Carrier, Kind};
use crate::operations::JobError;

/// An object nobody took leaves its bucket after a day (an abandoned transfer, a Hub that stopped mid-import).
pub const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// The chunk size of the objects the Hub writes: one message to the node each, under NATS's default 1 MiB payload limit.
const CHUNK: usize = 512 * 1024;

/// How many relay requests the Hub answers at once.
const RELAY_CONCURRENCY: usize = 16;

/// The most chunks and bytes one relay request has sent to a node.
const WINDOW_CHUNKS: u32 = 16;
const WINDOW_BYTES: u64 = 4 * 1024 * 1024;

/// `<prefix>-seed-archives`: the Hub's own bucket for the seed archives an earlier Hub release took. No node may use it.
pub fn seed_archive_bucket(prefix: &str) -> String {
    format!("{prefix}-seed-archives")
}

/// The bucket `name`, made when it does not exist yet. Only the Hub makes buckets.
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

/// Moves what a Hub from before the identities stored for `node` under its former `name` into the in-bucket of its identity `id`, and then
/// removes the bucket of the name. An object that is there already, whole, is not copied again, so a repeat goes on with the rest. While
/// the node is at an order on the message bus the bucket of the name stays: the agent may be half through one of its objects.
///
/// # Errors
/// Everything is still under the name, though some of it under the identity too.
pub(crate) async fn adopt_in_bucket(
    state: &AppState,
    node: &str,
    name: &str,
    id: crate::node_id::NodeId,
) -> Result<(), String> {
    use futures::TryStreamExt as _;
    use jetstream::object_store::InfoErrorKind;

    let (from, to) = (
        object::in_bucket(&state.subject_prefix, name),
        object::in_bucket(&state.subject_prefix, &id.to_string()),
    );
    if !state.bus.has_bucket(&from).await? {
        return Ok(());
    }
    let failed = |e: &dyn std::fmt::Display| format!("object bucket {from}: {e}");
    let store = bucket(&state.nats, from.clone()).await?;
    let target = bucket(&state.nats, to.clone()).await?;
    let objects = store.list().await.map_err(|e| failed(&e))?;
    let objects: Vec<_> = objects.try_collect().await.map_err(|e| failed(&e))?;
    for object in objects.into_iter().filter(|object| !object.deleted) {
        let name = &object.name;
        #[cfg(test)]
        {
            let mut slow = state.wires.test_slow.subscribe();
            let _ = slow.wait_for(|slow| !slow).await;
        }
        // The metadata comes last, so what has it is whole. One that this Hub stored since stays too.
        if target.info(name).await.is_ok_and(|info| !info.deleted) {
            continue;
        }
        let copied = copy_to_node(&state.nats, &store, false, &from, to.clone(), name).await;
        // Whoever deleted it meanwhile began here, and was too early for the copy. From now on they find that too.
        let deleted = match store.info(name).await {
            Ok(info) => info.deleted,
            Err(e) if e.kind() == InfoErrorKind::NotFound => true,
            Err(e) => return Err(failed(&e)),
        };
        if deleted {
            if target.info(name).await.is_ok_and(|info| !info.deleted) {
                target.delete(name).await.map_err(|e| failed(&e))?;
            }
            continue;
        }
        copied?;
        let copy = target.info(name).await.map_err(|e| failed(&e))?;
        if (copy.size, &copy.digest) != (object.size, &object.digest) {
            drop_object(&target, name).await;
            return Err(format!("the copy of {name} from {from} is another object"));
        }
    }
    let at_work = async || {
        let orders = crate::db::order_transports::unfinished_on(node, chrono::Utc::now()).await;
        orders.map_err(|e| failed(&e))
    };
    while at_work().await? > 0 {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    let js = jetstream::new(state.nats.clone());
    js.delete_object_store(&from)
        .await
        .map_err(|e| failed(&e))?;
    Ok(())
}

/// Makes node `node`'s out-bucket when it does not exist yet, so the node can write into it.
pub async fn ensure_out_bucket(state: &AppState, node: &str) -> Result<(), String> {
    #[cfg(any(test, feature = "test-fixtures"))]
    if state.bus.agent().is_some() {
        return Ok(());
    }
    let name = out_bucket(state, node).await?;
    bucket(&state.nats, name).await.map(drop)
}

/// Lets node `node` alone read the seed archive `name`, and answers what carries it there: what the node is ready for
/// ([`crate::bulk::hub_carrier`]), or NATS for an archive that an earlier Hub release took and only the seed bucket holds.
/// The upload stays for another create until [`discard_seed`].
///
/// # Errors
/// As [`crate::bulk::hub_carrier`], though reading the seed bucket needs no address of the Hub's lane;
/// `instance.seed_archive_missing` when there is no such archive or it could not be handed over. A node that pinned
/// another Hub's key gets neither kind.
pub async fn hand_over_seed(state: &AppState, node: &str, name: &str) -> Result<Carrier, JobError> {
    let failed = |error: String| JobError::coded("instance.seed_archive_missing", error);
    let file = match state.artifacts.open(Place::SeedArchives, name) {
        Ok((file, _)) => file,
        Err(error) if error.code() == Some(orbit_bulk::code::MISSING) => {
            crate::bulk::carrier(state, &[node]).await?;
            hand_over(state, Source::SeedArchives, node, name)
                .await
                .map_err(failed)?;
            return Ok(Carrier::Nats);
        }
        Err(error) => return Err(failed(error.to_string())),
    };
    let carrier = crate::bulk::hub_carrier(state, node).await?;
    match carrier {
        Carrier::Bulk => {
            let id = stores_under(state, node).await.map_err(failed)?;
            state
                .artifacts
                .link_seed(&id, name)
                .map_err(|e| failed(e.to_string()))?;
        }
        Carrier::Nats => {
            let mut file = tokio::fs::File::from_std(file);
            put_for_node(state, node, name, &mut file)
                .await
                .map_err(failed)?;
        }
    }
    Ok(carrier)
}

/// Removes the seed archive `name` once node `node` imported it. `carried` is what [`hand_over_seed`] answered; none when
/// an earlier run of the create handed it over.
pub async fn discard_seed(state: &AppState, carried: Option<Carrier>, node: &str, name: &str) {
    let stored = state.artifacts.open(Place::SeedArchives, name).is_ok();
    for place in [Place::In(node), Place::SeedArchives] {
        discard(state, Carrier::Bulk, place, name).await;
    }
    if carried != Some(Carrier::Bulk) {
        delete(state, Place::In(node), name).await;
        if !stored {
            delete(state, Place::SeedArchives, name).await;
        }
    }
}

/// Stores 1 to `limit` bytes of `data` as `name` for node `node` alone, where `carrier` reads it from.
///
/// # Errors
/// `data` or the store failed. Nothing stays then.
pub async fn stage_for_node(
    state: &AppState,
    carrier: Carrier,
    node: &str,
    name: &str,
    kind: Kind,
    data: &mut (impl tokio::io::AsyncRead + Unpin),
    limit: u64,
) -> Result<object::Written, String> {
    match carrier {
        Carrier::Nats => put_verified_for_node(state, node, name, data, limit).await,
        Carrier::Bulk => {
            let id = stores_under(state, node).await?;
            let stored = state
                .artifacts
                .put(Place::In(&id), name, kind, data, limit)
                .await
                .map_err(|e| e.to_string())?;
            Ok(object::Written {
                bytes: stored.bytes,
                sha256: stored.sha256,
            })
        }
    }
}

/// Lets node `node` send the Hub one object `name` of at most `limit` bytes over `carrier`. With `write_once` the first
/// upload over the bulk lane uses the name up; over NATS the node itself refuses a second one.
///
/// # Errors
/// The bucket could not be made, or the name was used before.
pub async fn expect_from_node(
    state: &AppState,
    carrier: Carrier,
    node: &str,
    name: &str,
    kind: Kind,
    limit: u64,
    write_once: bool,
) -> Result<(), String> {
    match carrier {
        Carrier::Nats => ensure_out_bucket(state, node).await,
        Carrier::Bulk => {
            let id = stores_under(state, node).await?;
            state
                .artifacts
                .expect(&id, name, kind, limit, write_once)
                .map_err(|e| e.to_string())
        }
    }
}

/// Removes object `name` from where `carrier` keeps `place`. A failure is only logged: it expires in a day.
pub async fn discard(state: &AppState, carrier: Carrier, place: Place<'_>, name: &str) {
    match carrier {
        Carrier::Nats => delete(state, place, name).await,
        Carrier::Bulk => {
            let removed = async {
                let place = place.on_disk().await?;
                let removed = state.artifacts.remove(place.borrow(), name);
                removed.map_err(|error| error.to_string())
            };
            if let Err(error) = removed.await {
                tracing::warn!(%error, artifact = name, "an artifact stays until it expires");
            }
        }
    }
}

/// Stores `data` as object `name` in node `node`'s in-bucket, in chunks the relay has sent to it.
pub async fn put_for_node(
    state: &AppState,
    node: &str,
    name: &str,
    data: &mut (impl tokio::io::AsyncRead + Unpin),
) -> Result<(), String> {
    let target = object::in_bucket(&state.subject_prefix, &stores_under(state, node).await?);
    #[cfg(any(test, feature = "test-fixtures"))]
    if let Some(agent) = state.bus.agent() {
        use tokio::io::AsyncReadExt as _;
        let mut bytes = Vec::new();
        data.read_to_end(&mut bytes)
            .await
            .map_err(|error| format!("read object {name}: {error}"))?;
        let len = bytes.len();
        agent.put_object(&target, name, bytes);
        agent.object_moved(format!("{target}: {name} ({len} bytes)"));
        return Ok(());
    }
    put_in(&state.nats, target, name, data).await
}

/// Streams `data` (bounded to `1..=limit` bytes) into node `node`'s in-bucket as `name`, computes its
/// immutable size and SHA-256, and verifies the stored object metadata matches before returning.
///
/// Any failed, empty, oversized, or mismatched upload removes the object from the bucket.
pub async fn put_verified_for_node(
    state: &AppState,
    node: &str,
    name: &str,
    data: &mut (impl tokio::io::AsyncRead + Unpin),
    limit: u64,
) -> Result<object::Written, String> {
    use data_encoding::HEXLOWER;
    use sha2::{Digest as _, Sha256};
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, ReadBuf};

    if !object::is_out_name(name) {
        return Err(format!("object name {name} is not one valid subject token"));
    }
    if limit == 0 {
        return Err("object transfer limit must be positive".into());
    }

    let target = object::in_bucket(&state.subject_prefix, &stores_under(state, node).await?);
    #[cfg(any(test, feature = "test-fixtures"))]
    if let Some(agent) = state.bus.agent() {
        use tokio::io::AsyncReadExt as _;
        let mut bytes = Vec::new();
        data.take(limit.saturating_add(1))
            .read_to_end(&mut bytes)
            .await
            .map_err(|error| format!("read object {name}: {error}"))?;
        if bytes.is_empty() || bytes.len() as u64 > limit {
            return Err(format!("object {name} must hold 1 to {limit} bytes"));
        }
        let sha256 = HEXLOWER.encode(&Sha256::digest(&bytes));
        let len = bytes.len() as u64;
        agent.put_object(&target, name, bytes);
        agent.object_moved(format!("{target}: {name} ({len} bytes)"));
        return Ok(object::Written { bytes: len, sha256 });
    }

    struct BoundedHasher<'a, R> {
        inner: &'a mut R,
        limit: u64,
        bytes: u64,
        sha256: Sha256,
        too_large: bool,
    }

    impl<R: AsyncRead + Unpin> AsyncRead for BoundedHasher<'_, R> {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            let before = buf.filled().len();
            match Pin::new(&mut *this.inner).poll_read(cx, buf) {
                Poll::Ready(Ok(())) => {
                    let added = &buf.filled()[before..];
                    this.bytes = this.bytes.saturating_add(added.len() as u64);
                    if this.bytes > this.limit {
                        this.too_large = true;
                        return Poll::Ready(Err(io::Error::other("object exceeds transfer limit")));
                    }
                    this.sha256.update(added);
                    Poll::Ready(Ok(()))
                }
                other => other,
            }
        }
    }

    let store = bucket(&state.nats, target.clone()).await?;
    let mut reader = BoundedHasher {
        inner: data,
        limit,
        bytes: 0,
        sha256: Sha256::new(),
        too_large: false,
    };
    if let Err(err) = put(&store, name, &mut reader).await {
        if reader.too_large {
            return Err(format!("object {name} must hold 1 to {limit} bytes"));
        }
        return Err(err);
    }
    if reader.bytes == 0 {
        drop_object(&store, name).await;
        return Err(format!("object {name} must hold 1 to {limit} bytes"));
    }
    let written = object::Written {
        bytes: reader.bytes,
        sha256: HEXLOWER.encode(&reader.sha256.finalize()),
    };
    let info = store
        .info(name)
        .await
        .map_err(|e| format!("read object {name} in {target}: {e}"))?;
    let expected = Expected {
        bytes: written.bytes,
        sha256: &written.sha256,
    };
    if !holds_expected(&info, name, expected) {
        drop_object(&store, name).await;
        return Err(format!(
            "stored object {name} in {target} does not match the uploaded size and digest"
        ));
    }
    Ok(written)
}

/// Stores `data` as object `name` in the in-bucket `target`.
pub async fn put_in(
    nats: &async_nats::Client,
    target: String,
    name: &str,
    data: &mut (impl tokio::io::AsyncRead + Unpin),
) -> Result<(), String> {
    let store = bucket(nats, target).await?;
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

/// Where an object comes from: a node's out-bucket, or the Hub's seed archive bucket.
#[derive(Debug, Clone, Copy)]
pub enum Source<'a> {
    Out(&'a str),
    SeedArchives,
}

/// Where an object is: a node's in- or out-bucket, or the Hub's seed archive bucket.
#[derive(Debug, Clone, Copy)]
pub enum Place<'a> {
    In(&'a str),
    Out(&'a str),
    SeedArchives,
}

/// A [`Place`] in the artifact store, by its node's identity.
pub enum DiskPlace {
    In(String),
    Out(String),
    SeedArchives,
}

impl DiskPlace {
    #[must_use]
    pub fn borrow(&self) -> Place<'_> {
        match self {
            Self::In(node) => Place::In(node),
            Self::Out(node) => Place::Out(node),
            Self::SeedArchives => Place::SeedArchives,
        }
    }
}

/// [`crate::node_wire::stores_under`].
async fn stores_under(state: &AppState, node: &str) -> Result<String, String> {
    let id = crate::node_wire::stores_under(state, node).await;
    id.map_err(|error| error.to_string())
}

async fn identity(node: &str) -> Result<String, String> {
    let id = crate::node_wire::identity(node).await;
    id.map_err(|error| error.to_string())
}

impl Place<'_> {
    /// The place in the artifact store.
    ///
    /// # Errors
    /// As [`crate::node_wire::identity`].
    pub async fn on_disk(self) -> Result<DiskPlace, String> {
        Ok(match self {
            Self::In(node) => DiskPlace::In(identity(node).await?),
            Self::Out(node) => DiskPlace::Out(identity(node).await?),
            Self::SeedArchives => DiskPlace::SeedArchives,
        })
    }

    async fn bucket(self, state: &AppState) -> Result<String, String> {
        Ok(match self {
            Self::In(node) => in_bucket(state, node).await?,
            Self::Out(node) => out_bucket(state, node).await?,
            Self::SeedArchives => seed_archive_bucket(&state.subject_prefix),
        })
    }
}

async fn in_bucket(state: &AppState, node: &str) -> Result<String, String> {
    let bucket = crate::node_wire::in_bucket(state, node).await;
    bucket.map_err(|error| error.to_string())
}

async fn out_bucket(state: &AppState, node: &str) -> Result<String, String> {
    let bucket = crate::node_wire::out_bucket(state, node).await;
    bucket.map_err(|error| error.to_string())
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
    let source = place.bucket(state).await?;
    let target = object::in_bucket(&state.subject_prefix, &stores_under(state, to).await?);
    // Tests: the fake agent stands in for the object store.
    #[cfg(any(test, feature = "test-fixtures"))]
    if let Some(agent) = state.bus.agent() {
        agent.object_moved(format!("{source} -> {target}: {name}"));
        return Ok(());
    }
    let from_store = bucket(&state.nats, source.clone()).await?;
    let check = matches!(from, Source::Out(_));
    copy_to_node(&state.nats, &from_store, check, &source, target, name).await?;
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
/// deletes it ([`delete`]) only once it durably recorded the copy, so a Hub restart between the copy and that record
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
    let source = out_bucket(state, from).await?;
    let target = object::in_bucket(&state.subject_prefix, &stores_under(state, to).await?);
    // Tests: the fake agent stands in for the object store.
    #[cfg(any(test, feature = "test-fixtures"))]
    if let Some(agent) = state.bus.agent() {
        agent.object_moved(format!("{source} -> {target} (kept): {name}"));
        agent.copied().await;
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
        &from_store,
        false,
        &source,
        target.clone(),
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

/// [`take_verified_node_object`] for an object that `carrier` brought from node `node`.
///
/// # Errors
/// As there.
pub async fn take_verified(
    state: &AppState,
    carrier: Carrier,
    node: &str,
    name: &str,
    expected: Expected<'_>,
    limit: u64,
) -> Result<Vec<u8>, TakeVerifiedError> {
    if carrier == Carrier::Nats {
        return take_verified_node_object(state, node, name, expected, limit).await;
    }
    let id = identity(node).await;
    let id = id.map_err(TakeVerifiedError::Unavailable)?;
    let (bytes, stored) =
        state
            .artifacts
            .take(&id, name, limit)
            .await
            .map_err(|error| match error.code() {
                Some(orbit_bulk::code::DIGEST_MISMATCH) => {
                    TakeVerifiedError::Mismatch(error.to_string())
                }
                Some(orbit_bulk::code::TOO_LARGE) => TakeVerifiedError::Refused(error.to_string()),
                _ => TakeVerifiedError::Unavailable(error.to_string()),
            })?;
    if stored.bytes != expected.bytes
        || !crate::api::constant_time_eq(stored.sha256.as_bytes(), expected.sha256.as_bytes())
    {
        return Err(TakeVerifiedError::Mismatch(format!(
            "artifact {name} of {node} did not match expected size/digest"
        )));
    }
    Ok(bytes)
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

/// Copies object `name` from `from` (the bucket `source`) into the in-bucket `target` of a node; `check` the metadata first when a
/// node wrote it.
pub async fn copy_to_node(
    nats: &async_nats::Client,
    from: &ObjectStore,
    check: bool,
    source: &str,
    target: String,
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
    put_in(nats, target, name, &mut reader).await
}

/// Takes one bounded object from the authenticated source node's out-bucket.
pub async fn take_node_object(
    state: &AppState,
    node: &str,
    name: &str,
    limit: u64,
) -> Result<Vec<u8>, String> {
    use tokio::io::AsyncReadExt as _;

    let source = out_bucket(state, node).await?;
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
/// store client follows the bucket, chunk subject and link it names. A link or another bucket would have the Hub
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

/// Why [`take_verified_node_object`] rejected an object from a node's out-bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TakeVerifiedError {
    /// The object was not found in the node's out-bucket or could not be read.
    Unavailable(String),
    /// The object metadata failed node-ownership validation or exceeded the allowed transfer limit.
    Refused(String),
    /// The object's recorded or actual byte length or SHA-256 digest did not match `expected`.
    Mismatch(String),
}

impl std::fmt::Display for TakeVerifiedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(msg) | Self::Refused(msg) | Self::Mismatch(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for TakeVerifiedError {}

/// Takes one bounded object from the authenticated source node's out-bucket, verifying ownership metadata,
/// exact byte length, and actual SHA-256 digest of the downloaded bytes. Always deletes the object from the
/// out-bucket, even when verification fails.
pub async fn take_verified_node_object(
    state: &AppState,
    node: &str,
    name: &str,
    expected: Expected<'_>,
    limit: u64,
) -> Result<Vec<u8>, TakeVerifiedError> {
    use data_encoding::HEXLOWER;
    use sha2::{Digest as _, Sha256};
    use tokio::io::AsyncReadExt as _;

    if !object::is_out_name(name) {
        return Err(TakeVerifiedError::Refused(format!(
            "object name {name} is not one valid subject token"
        )));
    }
    if expected.bytes == 0 || expected.bytes > limit {
        return Err(TakeVerifiedError::Refused(format!(
            "expected object size {} must be within 1..={limit}",
            expected.bytes
        )));
    }
    if expected.sha256.len() != 64
        || !expected
            .sha256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(TakeVerifiedError::Refused(
            "expected SHA-256 must be 64 lowercase hexadecimal characters".into(),
        ));
    }

    let source = out_bucket(state, node)
        .await
        .map_err(TakeVerifiedError::Unavailable)?;
    #[cfg(any(test, feature = "test-fixtures"))]
    if let Some(agent) = state.bus.agent() {
        let Some(bytes) = agent.take_object(&source, name) else {
            return Err(TakeVerifiedError::Unavailable(format!(
                "object {name} is missing from {source}"
            )));
        };
        agent.object_moved(format!("{source} -> taken: {name}"));
        if bytes.len() as u64 > limit {
            return Err(TakeVerifiedError::Refused(
                "the node's object exceeds the transfer limit".into(),
            ));
        }
        let actual_sha = HEXLOWER.encode(&Sha256::digest(&bytes));
        if bytes.len() as u64 != expected.bytes
            || !crate::api::constant_time_eq(actual_sha.as_bytes(), expected.sha256.as_bytes())
        {
            return Err(TakeVerifiedError::Mismatch(format!(
                "object {name} in {source} did not match expected size/digest"
            )));
        }
        return Ok(bytes);
    }

    let store = bucket(&state.nats, source.clone())
        .await
        .map_err(TakeVerifiedError::Unavailable)?;
    let info = store
        .info(name)
        .await
        .map_err(|error| TakeVerifiedError::Unavailable(format!("read object {name}: {error}")))?;
    let result = async {
        written_by_node(&info, &source, name).map_err(TakeVerifiedError::Refused)?;
        if info.size as u64 > limit {
            return Err(TakeVerifiedError::Refused(
                "the node's object exceeds the transfer limit".into(),
            ));
        }
        if !holds_expected(&info, name, expected) {
            return Err(TakeVerifiedError::Mismatch(format!(
                "object {name} in {source} metadata did not match expected size/digest"
            )));
        }
        let mut bytes = Vec::new();
        let reader = store
            .get(name)
            .await
            .map_err(|error| TakeVerifiedError::Unavailable(error.to_string()))?;
        reader
            .take(limit.saturating_add(1))
            .read_to_end(&mut bytes)
            .await
            .map_err(|error| TakeVerifiedError::Unavailable(error.to_string()))?;
        let actual_sha = HEXLOWER.encode(&Sha256::digest(&bytes));
        if bytes.len() as u64 != expected.bytes
            || !crate::api::constant_time_eq(actual_sha.as_bytes(), expected.sha256.as_bytes())
        {
            return Err(TakeVerifiedError::Mismatch(format!(
                "object {name} in {source} bytes did not match expected size/digest"
            )));
        }
        Ok(bytes)
    }
    .await;
    drop_object(&store, name).await;
    result
}

/// Deletes object `name` from `place`; a failure is only logged, as the object leaves after [`MAX_AGE`] anyway.
pub async fn delete(state: &AppState, place: Place<'_>, name: &str) {
    delete_former(state, place, name).await;
    let source = match place.bucket(state).await {
        Ok(source) => source,
        Err(error) => {
            tracing::warn!(%error, object = name, "object delete failed; it expires in a day");
            return;
        }
    };
    #[cfg(any(test, feature = "test-fixtures"))]
    if let Some(agent) = state.bus.agent() {
        agent.delete_object(&source, name);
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

/// Deletes object `name` from where a Hub from before the identities stored what `place` is now, if one is there. It goes from there
/// first, so that [`adopt_in_bucket`] does not bring it back.
async fn delete_former(state: &AppState, place: Place<'_>, name: &str) {
    let Place::In(node) = place else { return };
    let Ok(Some(former)) = crate::node_wire::former(node).await else {
        return;
    };
    drop_present(
        state,
        &object::in_bucket(&state.subject_prefix, &former),
        name,
    )
    .await;
}

/// [`delete`] for an object that may never have been there: it makes no bucket and writes nothing for an absent one.
pub async fn delete_present(state: &AppState, place: Place<'_>, name: &str) {
    delete_former(state, place, name).await;
    // A node that is nobody on NATS has no bucket there.
    if let Ok(source) = place.bucket(state).await {
        drop_present(state, &source, name).await;
    }
}

/// Deletes object `name` from the bucket `source` if both exist.
async fn drop_present(state: &AppState, source: &str, name: &str) {
    #[cfg(any(test, feature = "test-fixtures"))]
    if let Some(agent) = state.bus.agent() {
        if agent.has_object(source, name) {
            agent.delete_object(source, name);
            agent.object_moved(format!("{source} -> deleted: {name}"));
        }
        return;
    }
    let js = jetstream::new(state.nats.clone());
    if let Ok(store) = js.get_object_store(source).await
        && store.info(name).await.is_ok_and(|info| !info.deleted)
    {
        drop_object(&store, name).await;
    }
}

async fn drop_object(store: &ObjectStore, name: &str) {
    if let Err(err) = store.delete(name).await {
        tracing::warn!(%err, object = name, "object delete failed; it expires in a day");
    }
}

/// The node's publish-scoped Core NATS relay for object chunks, bulk lane requests and GitHub credentials, on the
/// subscription [`node_requests`] made.
pub async fn serve_node_requests(
    state: AppState,
    credentials: Credentials,
    requests: NodeRequests,
) -> anyhow::Result<()> {
    relay(
        state.nats.clone(),
        &state.subject_prefix,
        Some((&state.github_api, credentials)),
        Some(&state),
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
    relay(nats, &prefix, None, None, requests).await
}

pub async fn relay(
    nats: async_nats::Client,
    prefix: &str,
    github: Option<(&str, Credentials)>,
    bulk: Option<&AppState>,
    mut requests: NodeRequests,
) -> anyhow::Result<()> {
    let nats = &nats;
    requests
        .serve(RELAY_CONCURRENCY, |request| async move {
            match answer(nats, prefix, github, bulk, &request).await? {
                Some((headers, payload)) => request.reply.with_headers(headers, payload).await,
                None => Ok(()),
            }
        })
        .await;
    anyhow::bail!("node relay subscription ended")
}

/// Answers over the message bus from now on what the relay answers over NATS, each kind of request under its own name: one
/// chunk of an object in the node's own in-bucket for each read, the bulk lane's requests, and GitHub credentials.
pub fn answer_nodes(state: &AppState, credentials: Credentials) {
    let app = state.clone();
    state.asks.on_bytes(ask::OBJECT, move |node, payload| {
        let state = app.clone();
        async move {
            let request: object::ReadRequest = asks::read(&payload)?;
            let (nats, prefix) = (&state.nats, &state.subject_prefix);
            let failed = |error: JobError| Failure::Failed(error.to_string());
            let id = identity(&node).await.map_err(Failure::Failed)?;
            let former = crate::node_wire::former(&node).await.map_err(failed)?;
            let owner = Owner {
                id: &id,
                former: former.as_deref(),
            };
            let chunk = read_on_bus(nats, prefix, owner, &request)
                .await
                .map_err(|Missing| {
                    Refusal::new(object::BUS_MISSING, "the object is not there for the node")
                })?;
            Ok::<_, Failure>(object::BusChunk::encode(chunk.as_ref()))
        }
    });
    let app = state.clone();
    state.asks.on(ask::BULK, move |node: String, payload| {
        let state = app.clone();
        async move {
            Ok::<_, Failure>(match serde_json::from_slice(&payload) {
                Ok(request) => {
                    let id = identity(&node).await.map_err(Failure::Failed)?;
                    crate::bulk::answer(Some(&state), &id, &id, request).await
                }
                Err(_) => crate::bulk::malformed(),
            })
        }
    });
    let api = state.github_api.clone();
    state
        .asks
        .on(ask::GITHUB_CREDENTIAL, move |node: String, payload| {
            let api = api.clone();
            async move {
                Ok::<_, Failure>(match serde_json::from_slice(&payload) {
                    Ok(request) => credentials(&api, &node, request).await,
                    Err(_) => github_credentials::Reply::Unavailable,
                })
            }
        });
}

/// The headers and bytes for a validated relay request; None when `nats-server` sends the answer, a window of chunks.
/// Without `github` or `bulk`, those requests are answered as unavailable.
pub async fn answer(
    nats: &async_nats::Client,
    prefix: &str,
    github: Option<(&str, Credentials)>,
    bulk: Option<&AppState>,
    msg: &NodeRequest,
) -> anyhow::Result<Option<(HeaderMap, axum::body::Bytes)>> {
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
        return Ok(Some((headers, payload)));
    }
    let status = |s: &str| {
        let mut h = HeaderMap::new();
        h.insert(object::STATUS_HEADER, s);
        Ok(Some((h, axum::body::Bytes::new())))
    };
    let request = match ObjectRequest::read(&msg.payload) {
        ObjectRequest::Read(request) => request,
        ObjectRequest::Malformed => return status(object::FAILED),
        other => {
            let reply = match other {
                ObjectRequest::Bulk(request) => {
                    crate::bulk::answer(bulk, &msg.wire, &msg.id, request).await
                }
                _ => crate::bulk::malformed(),
            };
            return Ok(Some((HeaderMap::new(), serde_json::to_vec(&reply)?.into())));
        }
    };
    let owner = Owner {
        id: &msg.id,
        former: (msg.wire != msg.id).then_some(&*msg.wire),
    };
    if let Some(batch) = request.batch {
        let target = request.inbox.as_deref().unwrap_or(msg.reply.inbox());
        let fits = |bucket| NodeReply::direct_get_fits(target, &format!("OBJ_{bucket}"));
        if !subject::own_inbox(&msg.wire, target) || !owner.buckets(prefix).all(fits) {
            return status(object::FAILED);
        }
        let Ok((bucket, info)) = own_object(nats, prefix, owner, &request).await else {
            return status(object::MISSING);
        };
        let stream = format!("OBJ_{bucket}");
        let Some(from) = first_after(request.after).filter(|_| info.chunks > 0) else {
            return status(object::END);
        };
        let window = window(&bucket, &info.nuid, from, batch, request.max_bytes);
        msg.reply.direct_get_to(target, &stream, &window).await?;
        return Ok(None);
    }
    let chunk = async {
        let (bucket, info) = own_object(nats, prefix, owner, &request).await?;
        next_chunk(nats, &bucket, &info, request.after).await
    };
    match chunk.await {
        Ok(Some((seq, payload))) => {
            let mut h = HeaderMap::new();
            h.insert(object::SEQ_HEADER, seq.to_string().as_str());
            Ok(Some((h, payload)))
        }
        Ok(None) => status(object::END),
        Err(Missing) => status(object::MISSING),
    }
}

struct Missing;

/// Whose object is asked for.
#[derive(Debug, Clone, Copy)]
struct Owner<'a> {
    id: &'a str,
    /// The name that the node still has, under which a Hub from before the identities stored its objects.
    former: Option<&'a str>,
}

impl Owner<'_> {
    /// Where its objects may be: this Hub stores all of them in the first one.
    fn buckets(self, prefix: &str) -> impl Iterator<Item = String> {
        let nodes = [Some(self.id), self.former].into_iter().flatten();
        let buckets: Vec<_> = nodes.map(|node| object::in_bucket(prefix, node)).collect();
        buckets.into_iter()
    }
}

/// Set in each place that a read over the message bus gets in the bucket of an identity. Without it, a place is one in the bucket of a
/// name: a Hub from before the identities gave it out, or this one for an object that is only there. The two buckets count their chunks
/// apart, so a place in one says nothing about the other. No bucket counts this far.
const UNDER_THE_IDENTITY: u64 = 1 << 62;

/// The next chunk of the object that `owner` asks for over the message bus. Its place names the bucket it is from, and the read goes on
/// in that one, whatever happens to the object's other copy meanwhile.
async fn read_on_bus(
    nats: &async_nats::Client,
    prefix: &str,
    owner: Owner<'_>,
    request: &object::ReadRequest,
) -> Result<Option<object::BusChunk>, Missing> {
    let own = Some((object::in_bucket(prefix, owner.id), UNDER_THE_IDENTITY));
    let former = owner
        .former
        .map(|name| (object::in_bucket(prefix, name), 0));
    let places = match request.after {
        // The metadata comes last, so what the identity has is whole.
        0 => [own, former],
        after if after & UNDER_THE_IDENTITY != 0 => [own, None],
        _ => [former, None],
    };
    for (bucket, mark) in places.into_iter().flatten() {
        if let Some(info) = look_up(nats, &bucket, &request.name).await? {
            let chunk = next_chunk(nats, &bucket, &info, request.after & !UNDER_THE_IDENTITY);
            return Ok(chunk.await?.map(|(seq, bytes)| object::BusChunk {
                seq: seq | mark,
                bytes,
            }));
        }
    }
    Err(Missing)
}

/// The bucket and metadata of the object that `owner` asks for over NATS. A deleted object or a link to another one is missing.
///
/// A place there is the bare sequence of its bucket, for `nats-server` sends a window itself. So the choice cannot depend on it: while the
/// object is under the node's name it is read there from start to end, unless this Hub stored another one for the identity since.
async fn own_object(
    nats: &async_nats::Client,
    prefix: &str,
    owner: Owner<'_>,
    request: &object::ReadRequest,
) -> Result<(String, jetstream::object_store::ObjectInfo), Missing> {
    let own = object::in_bucket(prefix, owner.id);
    let stored = look_up(nats, &own, &request.name).await?;
    if let Some(name) = owner.former {
        let former = object::in_bucket(prefix, name);
        if let Some(info) = look_up(nats, &former, &request.name).await?
            && stored
                .as_ref()
                .is_none_or(|own| (own.size, &own.digest) == (info.size, &info.digest))
        {
            return Ok((former, info));
        }
    }
    stored.map(|info| (own, info)).ok_or(Missing)
}

/// How often the relay asks a broker that does not answer, before the node hears that its object is not there: that fails its order.
const LOOK_UPS: u32 = 5;
const LOOK_UP_PAUSE: std::time::Duration = std::time::Duration::from_millis(200);

/// The metadata of object `name` in `bucket`; none when it, or the bucket, does not exist.
async fn look_up(
    nats: &async_nats::Client,
    bucket: &str,
    name: &str,
) -> Result<Option<jetstream::object_store::ObjectInfo>, Missing> {
    use jetstream::object_store::InfoErrorKind;

    let js = jetstream::new(nats.clone());
    for attempt in 1..=LOOK_UPS {
        // The object store's own lookup hides why it failed, so ask for its stream first.
        let failed = match js.get_stream(format!("OBJ_{bucket}")).await {
            Err(e) if crate::bus::missing_stream(&e) => return Ok(None),
            Err(e) => e.to_string(),
            Ok(_) => match js.get_object_store(bucket).await {
                Err(e) => e.to_string(),
                Ok(store) => match store.info(name).await {
                    Ok(info) => {
                        let link = info.options.as_ref().is_some_and(|o| o.link.is_some());
                        return Ok((!info.deleted && !link).then_some(info));
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            InfoErrorKind::NotFound | InfoErrorKind::InvalidName
                        ) =>
                    {
                        return Ok(None);
                    }
                    Err(e) => e.to_string(),
                },
            },
        };
        tracing::warn!(object = name, %bucket, attempt, error = %failed, "cannot look an object up");
        tokio::time::sleep(LOOK_UP_PAUSE).await;
    }
    Err(Missing)
}

/// The direct get for the chunks `nuid` of `bucket` from stream sequence `from` on, within the relay's caps. NATS reads
/// a 0 as no limit, so neither cap may be one.
fn window(
    bucket: &str,
    nuid: &str,
    from: u64,
    batch: u32,
    max_bytes: Option<u64>,
) -> serde_json::Value {
    serde_json::json!({
        "batch": batch.clamp(1, WINDOW_CHUNKS),
        "max_bytes": max_bytes.unwrap_or(WINDOW_BYTES).clamp(1, WINDOW_BYTES),
        "seq": from,
        "next_by_subj": object::chunk_subject(bucket, nuid),
    })
}

/// The first chunk of the object `info` of `bucket` that is stored after `after`, with its stream sequence; None past the last chunk.
async fn next_chunk(
    nats: &async_nats::Client,
    bucket: &str,
    info: &jetstream::object_store::ObjectInfo,
    after: u64,
) -> Result<Option<(u64, axum::body::Bytes)>, Missing> {
    let stream = jetstream::new(nats.clone())
        .get_stream(format!("OBJ_{bucket}"))
        .await
        .map_err(|_| Missing)?;
    // No stream sequence follows `u64::MAX`: the read is past the last chunk, never back at the first.
    let Some(from) = first_after(after) else {
        return Ok(None);
    };
    match stream
        .direct_get_next_for_subject(object::chunk_subject(bucket, &info.nuid), Some(from))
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
        assert!(!subject::own_inbox("a", "alt.agent.b.orders"));
    }

    /// A subject of `len` bytes in node `a`'s inbox.
    fn inbox_of(len: usize) -> String {
        format!("{:x<len$}", "_INBOX.a.")
    }

    /// The longest target whose direct get stays within the 4096 bytes `nats-server` takes as one line, with room for a
    /// payload size of 20 digits.
    fn longest_target() -> usize {
        let id = crate::node_id::NodeId::new();
        4096 - format!("PUB $JS.API.DIRECT.GET.OBJ_alt-in-{id}  \r\n").len() - 20
    }

    /// Window targets outside node `a`'s inbox, no single subject in it, or too long for a direct get.
    fn refused_targets() -> Vec<String> {
        let mut targets = [
            "_INBOX.b.x1",
            "_INBOX.a",
            "_INBOX.ab.x1",
            "_INBOX.a.*",
            "_INBOX.a.>",
            "alt.agent.b.orders",
            "$JS.API.STREAM.DELETE.OBJ_alt-in-a",
            "_R_.x",
            "",
        ]
        .map(String::from)
        .to_vec();
        targets.extend([inbox_of(longest_target() + 1), inbox_of(8 * 1024)]);
        targets
    }

    /// What [`answer`] refuses a window for `target` with, as the request's `inbox` and as its bare reply subject.
    async fn refusals(nats: &async_nats::Client, target: &str) -> [Option<String>; 2] {
        let named = sent_to("dump-0001", target);
        let bare = read("dump-0001", Some(8), None);
        let mut refusals = [None, None];
        for (refusal, (request, reply)) in refusals
            .iter_mut()
            .zip([(named, "_INBOX.a.reply"), (bare, target)])
        {
            let payload = serde_json::to_vec(&request).unwrap();
            let mut request = crate::node_requests::unchecked(nats, "a", reply, payload);
            request.id = crate::node_id::NodeId::new().to_string();
            let answer = answer(nats, "alt", None, None, &request).await.unwrap();
            *refusal = answer.and_then(|(headers, payload)| {
                assert!(payload.is_empty());
                Some(headers.get(object::STATUS_HEADER)?.to_string())
            });
        }
        refusals
    }

    #[tokio::test]
    async fn a_window_for_a_refused_target_fails() {
        let state = AppState::offline().await;
        for target in &refused_targets() {
            let failed = Some(object::FAILED.to_owned());
            assert_eq!(
                refusals(&state.nats, target).await,
                [failed.clone(), failed],
                "{target:?}"
            );
        }
    }

    /// One subject answers both kinds of request, each in its own form.
    #[laravel::test(app = crate::testing::testing)]
    async fn the_relay_answers_object_reads_and_bulk_requests(app: laravel::Application) {
        use orbit_proto::bulk::Reply;

        let state = (*crate::testing::state(&app).await).clone();
        let ask = async |payload: serde_json::Value, bulk: Option<&AppState>| {
            let payload = payload.to_string().into_bytes();
            let request = crate::node_requests::unchecked(&state.nats, "a", "_INBOX.a.x", payload);
            answer(&state.nats, "alt", None, bulk, &request)
                .await
                .unwrap()
                .unwrap()
        };
        let status =
            |headers: &HeaderMap| headers.get(object::STATUS_HEADER).map(|s| s.to_string());

        // No broker is behind this state: the reads end where they look for the object.
        for (payload, expected) in [
            (
                serde_json::json!({"name": "dump-0001", "after": 0}),
                object::MISSING,
            ),
            (
                serde_json::json!({"name": "dump-0001", "after": 0, "batch": 8, "inbox": "_INBOX.a.y"}),
                object::MISSING,
            ),
            (
                serde_json::json!({"name": "dump-0001", "after": "x"}),
                object::FAILED,
            ),
            (serde_json::json!({}), object::FAILED),
        ] {
            let (headers, body) = ask(payload.clone(), Some(&state)).await;
            assert_eq!(status(&headers).as_deref(), Some(expected), "{payload}");
            assert!(body.is_empty(), "{payload}");
        }

        let key = orbit_bulk::identity::NodeKey::generate().unwrap();
        let certify = serde_json::json!({"certify": {"public_key": key.public_pem()}});
        let ticket =
            serde_json::json!({"ticket": {"artifact": "dump-0001", "direction": "download"}});
        // The bus has a name for each kind of request, and answers with the same bytes.
        answer_nodes(&state, |_, _, _| {
            Box::pin(std::future::ready(github_credentials::Reply::Denied))
        });
        let now = chrono::Utc::now();
        crate::db::insert_node("a", "a", &[], now).await.unwrap();
        crate::db::set_nats_key("a", "key").await.unwrap();
        for payload in [serde_json::json!({"certify": 1}), ticket.clone()] {
            let (_, over_nats) = ask(payload.clone(), Some(&state)).await;
            let over_bus = state.asks.test_ask(ask::BULK, "a", payload.to_string());
            assert_eq!(over_bus.await.unwrap(), over_nats, "{payload}");
        }
        for (payload, expected) in [
            (r#"{"instance_id":1}"#, github_credentials::Reply::Denied),
            ("synthetic-secret", github_credentials::Reply::Unavailable),
        ] {
            let over_bus = state.asks.test_ask(ask::GITHUB_CREDENTIAL, "a", payload);
            let expected = serde_json::to_vec(&expected).unwrap();
            assert_eq!(over_bus.await.unwrap(), expected);
        }

        let (headers, body) = ask(certify.clone(), Some(&state)).await;
        assert_eq!(status(&headers), None);
        let Reply::Certificate { certificate, root } = serde_json::from_slice(&body).unwrap()
        else {
            panic!("a node gets its certificate");
        };
        key.certified(&certificate, &root).unwrap();
        for (payload, bulk, expected) in [
            (ticket, Some(&state), orbit_bulk::code::MISSING),
            (
                serde_json::json!({"ticket": 7}),
                Some(&state),
                "bulk.request_invalid",
            ),
            (certify, None, "bulk.unavailable"),
        ] {
            let (headers, body) = ask(payload.clone(), bulk).await;
            assert_eq!(status(&headers), None, "{payload}");
            let Reply::Refused { code, .. } = serde_json::from_slice(&body).unwrap() else {
                panic!("{payload}");
            };
            assert_eq!(code, expected, "{payload}");
        }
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
        let whole = serde_json::json!({"name": "t1", "bucket": "alt-in-b", "nuid": "N1",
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
                serde_json::json!({"link": {"bucket": "alt-in-c", "name": "t1"}}),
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
        let own = serde_json::json!({"name": "op-00000001", "bucket": "alt-out-a",
            "nuid": "op-00000001", "size": 3, "chunks": 1});
        assert!(written_by_node(&info(own.clone()), "alt-out-a", "op-00000001").is_ok());
        for (key, value) in [
            ("bucket", serde_json::json!("alt-in-b")),
            ("nuid", serde_json::json!("ABCDEF")),
            ("name", serde_json::json!("op-00000002")),
            ("deleted", serde_json::json!(true)),
            (
                "options",
                serde_json::json!({"link": {"bucket": "alt-in-b", "name": "dump.sql"}}),
            ),
        ] {
            let mut other = own.clone();
            other[key] = value;
            assert!(
                written_by_node(&info(other), "alt-out-a", "op-00000001").is_err(),
                "{key}"
            );
        }
    }

    #[test]
    fn a_window_never_leaves_the_relays_caps() {
        let caps = |batch, max_bytes| {
            let get = window("alt-in-a", "N1", 42, batch, max_bytes);
            assert_eq!(get["seq"], 42);
            assert_eq!(get["next_by_subj"], "$O.alt-in-a.C.N1");
            (
                get["batch"].as_u64().unwrap(),
                get["max_bytes"].as_u64().unwrap(),
            )
        };
        assert_eq!(caps(8, Some(1024)), (8, 1024));
        assert_eq!(caps(0, None), (1, 4_194_304));
        assert_eq!(caps(1, Some(0)), (1, 1));
        assert_eq!(caps(17, Some(4_194_305)), (16, 4_194_304));
        assert_eq!(caps(u32::MAX, Some(u64::MAX)), (16, 4_194_304));
    }

    /// A broker with the auth callout and the relay, a node `a` and what the relay asks of `nats-server` for it.
    struct Relay {
        live: crate::nats_auth::tests::Live,
        a: async_nats::Client,
        b: async_nats::Client,
        /// Node `a`'s requests on its relay subject.
        requests: async_nats::Subscriber,
        /// Every direct get on `a`'s in-bucket, the relay's metadata reads included.
        gets: async_nats::Subscriber,
        /// Node `a`'s in-bucket, which has its identity, while its agent still knows itself by its name.
        bucket: String,
    }

    impl Relay {
        async fn start() -> Self {
            let (a, b) = (nkeys::KeyPair::new_user(), nkeys::KeyPair::new_user());
            let live = crate::nats_auth::tests::Live::start(&[("a", &a), ("b", &b)]).await;
            let relay = node_requests(&live.hub, "alt").await.unwrap();
            for node in ["a", "b"] {
                crate::testing::ensure_node(node).await;
                crate::db::node_wire::test_legacy(node, None).await;
            }
            laravel::task::spawn(super::relay(live.hub.clone(), "alt", None, None, relay));
            // The test watches on a connection of its own, so the relay's traffic can be measured.
            let watch = live.hub_again().await;
            let requests = watch.subscribe("alt.agent.a.object").await.unwrap();
            let id = crate::db::node_ids::require("a").await.unwrap();
            let bucket = object::in_bucket("alt", &id.to_string());
            let gets = watch
                .subscribe(format!("$JS.API.DIRECT.GET.OBJ_{bucket}"))
                .await
                .unwrap();
            watch.flush().await.unwrap();
            live.hub.flush().await.unwrap();
            Self {
                a: live.node("a", &a).await,
                b: live.node("b", &b).await,
                live,
                requests,
                gets,
                bucket,
            }
        }

        async fn put(&self, name: &str, data: &[u8]) {
            put_in(&self.live.hub, self.bucket.clone(), name, &mut &data[..])
                .await
                .unwrap();
        }

        /// The windows the relay triggered since the last call, with their reply subjects.
        async fn windows(&mut self) -> Vec<(serde_json::Value, String)> {
            let mut windows = Vec::new();
            while let Some(get) = soon(&mut self.gets).await {
                let body: serde_json::Value = serde_json::from_slice(&get.payload).unwrap();
                if body.get("batch").is_some() {
                    windows.push((body, get.reply.unwrap().to_string()));
                }
            }
            windows
        }

        async fn requested(&mut self) -> usize {
            let mut requests = 0;
            while soon(&mut self.requests).await.is_some() {
                requests += 1;
            }
            requests
        }

        /// Node `a`'s request with `reply` as its reply subject.
        async fn ask(&self, request: &object::ReadRequest, reply: &str) {
            let payload = serde_json::to_vec(request).unwrap();
            self.a
                .publish_with_reply("alt.agent.a.object", reply.to_owned(), payload.into())
                .await
                .unwrap();
        }
    }

    async fn soon(messages: &mut async_nats::Subscriber) -> Option<async_nats::Message> {
        use futures::StreamExt as _;
        tokio::time::timeout(Duration::from_millis(500), messages.next())
            .await
            .ok()
            .flatten()
    }

    /// A message that must come, however busy the host is.
    async fn awaited(messages: &mut async_nats::Subscriber) -> async_nats::Message {
        use futures::StreamExt as _;
        tokio::time::timeout(Duration::from_secs(10), messages.next())
            .await
            .ok()
            .flatten()
            .expect("an answer within 10 seconds")
    }

    fn read(name: &str, batch: Option<u32>, max_bytes: Option<u64>) -> object::ReadRequest {
        object::ReadRequest {
            name: name.into(),
            after: 0,
            batch,
            max_bytes,
            inbox: None,
        }
    }

    /// A read of one window that names `inbox` for its chunks.
    fn sent_to(name: &str, inbox: &str) -> object::ReadRequest {
        object::ReadRequest {
            inbox: Some(inbox.into()),
            ..read(name, Some(8), None)
        }
    }

    fn header(message: &async_nats::Message, name: &str) -> Option<String> {
        let headers = message.headers.as_ref()?;
        headers.get(name).map(|v| v.as_str().to_owned())
    }

    /// Through a real `nats-server` with the callout: a node without any JetStream read permission downloads an object
    /// of several windows with one relay request each. `nats-server` sends the chunks to the node's own inbox, and none
    /// of their bytes leave through the Hub. A node that asks for single chunks still gets them.
    #[laravel::test(app = crate::testing::testing)]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_node_downloads_windows_the_hub_never_copies() {
        use sha2::Digest as _;
        use std::sync::atomic::Ordering;
        let mut relay = Relay::start().await;
        let data: Vec<u8> = (0..10_000_000u32).map(|i| (i % 251) as u8).collect();
        relay.put("dump-0001", &data).await;
        relay.windows().await;
        let sent = || {
            let statistics = relay.live.hub.statistics();
            statistics.out_bytes.load(Ordering::Relaxed)
        };
        let before = sent();
        let mut reader = object::Reader::new(relay.a.clone(), "alt", "a", "dump-0001");
        let (mut bytes, mut sha256) = (0, sha2::Sha256::new());
        while let Some(chunk) = reader.next().await.unwrap() {
            bytes += chunk.len();
            sha256.update(&chunk);
        }
        assert_eq!(bytes, data.len());
        assert_eq!(sha256.finalize(), sha2::Sha256::digest(&data));
        let copied = sent() - before;
        assert!(copied < 64 * 1024, "the Hub sent {copied} bytes");
        // 20 chunks of 512 KiB, 8 to a window.
        assert_eq!(relay.requested().await, 3);
        let windows = relay.windows().await;
        assert_eq!(windows.len(), 3);
        for (get, reply) in &windows {
            assert_eq!(get["batch"], 8);
            assert_eq!(get["max_bytes"], 4_194_304);
            assert!(subject::own_inbox("a", reply), "{reply}");
        }

        // The frames of one window are nats-server's own.
        let mut inbox = relay.a.subscribe("_INBOX.a.raw").await.unwrap();
        relay
            .ask(&read("dump-0001", Some(2), None), "_INBOX.a.raw")
            .await;
        for _ in 0..2 {
            let chunk = awaited(&mut inbox).await;
            assert!(header(&chunk, "Nats-Sequence").is_some());
            assert_eq!(header(&chunk, object::SEQ_HEADER), None);
            assert_eq!(chunk.payload.len(), CHUNK);
        }
        let end = awaited(&mut inbox).await;
        assert_eq!(end.status.map(|s| s.as_u16()), Some(204));
        assert_eq!(header(&end, "Nats-Num-Pending").as_deref(), Some("18"));

        // An agent that knows no windows: one chunk per request, sent by the relay.
        relay.windows().await;
        let (mut request, mut single) = (read("dump-0001", None, None), Vec::new());
        loop {
            let payload = serde_json::to_vec(&request).unwrap();
            let answer = relay
                .a
                .request("alt.agent.a.object", payload.into())
                .await
                .unwrap();
            let Some(seq) = header(&answer, object::SEQ_HEADER) else {
                let status = header(&answer, object::STATUS_HEADER);
                assert_eq!(status.as_deref(), Some(object::END));
                break;
            };
            request.after = seq.parse().unwrap();
            single.extend_from_slice(&answer.payload);
        }
        assert!(single == data, "read {} of {}", single.len(), data.len());

        // Over the message bus, where a window and an inbox mean nothing: the same chunks, only for the node they are for.
        let app = crate::testing::testing();
        app.scope(async || {
            let mut state = (*app.resolve::<AppState>().await).clone();
            state.nats = relay.live.hub.clone();
            state.subject_prefix = "alt".into();
            answer_nodes(&state, |_, _, _| {
                unreachable!("nobody asks for a credential")
            });
            for node in ["a", "b"] {
                let now = chrono::Utc::now();
                crate::db::insert_node(node, node, &[], now).await.unwrap();
                crate::db::set_nats_key(node, node).await.unwrap();
            }
            // This Hub has records of its own, in which the node is another one.
            let id = crate::db::node_ids::require("a").await.unwrap();
            let own = object::in_bucket("alt", &id.to_string());
            put_in(&state.nats, own, "dump-0001", &mut &data[..])
                .await
                .unwrap();
            let ask = async |node: &str, payload: Vec<u8>| {
                let answer = state.asks.test_ask(ask::OBJECT, node, payload).await;
                answer.map_err(|refusal| refusal.code)
            };
            let mut request = sent_to("dump-0001", "_INBOX.b.stolen");
            let mut over_bus = Vec::new();
            loop {
                let answer = ask("a", serde_json::to_vec(&request).unwrap()).await;
                let Some(chunk) = object::BusChunk::decode(&answer.unwrap()).unwrap() else {
                    break;
                };
                request.after = chunk.seq;
                over_bus.extend_from_slice(&chunk.bytes);
            }
            assert!(
                over_bus == data,
                "read {} of {}",
                over_bus.len(),
                data.len()
            );
            let own = serde_json::to_vec(&read("dump-0001", None, None)).unwrap();
            let missing = Err(object::BUS_MISSING.to_owned());
            assert_eq!(ask("b", own).await, missing, "it is for a");
            let malformed = ask("a", b"synthetic-secret".to_vec()).await;
            assert_eq!(malformed, Err(asks::INVALID.to_owned()));
        })
        .await;
        assert!(relay.windows().await.is_empty());
        assert_eq!(relay.live.violations(), Vec::<String>::new());
    }

    /// Through a real `nats-server`: a node's bulk request is answered as JSON on the subject its object reads use, and
    /// those go on beside it.
    #[laravel::test(app = crate::testing::testing)]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_node_asks_for_objects_and_bulk_tickets_on_one_subject() {
        use orbit_proto::bulk::{Direction, Reply, Request};

        let relay = Relay::start().await;
        relay.put("dump-0001", b"SELECT 1;").await;
        let ask = async |payload: Vec<u8>| {
            let asked = relay.a.request("alt.agent.a.object", payload.into());
            asked.await.unwrap()
        };
        for _ in 0..2 {
            let read = serde_json::to_vec(&read("dump-0001", None, None)).unwrap();
            let chunk = ask(read).await;
            assert!(header(&chunk, object::SEQ_HEADER).is_some());
            assert_eq!(&chunk.payload[..], b"SELECT 1;");

            let request = Request::Ticket {
                artifact: "dump-0001".into(),
                direction: Direction::Download,
            };
            let answer = ask(serde_json::to_vec(&request).unwrap()).await;
            assert_eq!(header(&answer, object::STATUS_HEADER), None);
            // This relay has no Hub state to sign with.
            let Reply::Refused { code, .. } = serde_json::from_slice(&answer.payload).unwrap()
            else {
                panic!("a refusal");
            };
            assert_eq!(code, "bulk.unavailable");
        }
        assert_eq!(relay.live.violations(), Vec::<String>::new());
    }

    /// Through a real `nats-server`: a rollback that cannot know what carried its export removes the object where one is, and
    /// makes no bucket where none is.
    #[laravel::test(app = crate::testing::testing)]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_deletion_of_what_may_be_absent_makes_no_bucket(
        _app: laravel::Application,
    ) {
        let live = crate::nats_auth::tests::Live::start(&[]).await;
        let mut state = AppState::offline().await;
        state.nats = live.hub.clone();
        crate::testing::ensure_node("a").await;
        let bucket_of = async |place: Place<'_>| place.bucket(&state).await.unwrap();
        let js = jetstream::new(live.hub.clone());

        delete_present(&state, Place::Out("a"), "export-0001").await;
        assert!(
            js.get_object_store(bucket_of(Place::Out("a")).await)
                .await
                .is_err()
        );

        put_for_node(&state, "a", "export-0001", &mut &b"export"[..])
            .await
            .unwrap();
        let store = js
            .get_object_store(bucket_of(Place::In("a")).await)
            .await
            .unwrap();
        for _ in 0..2 {
            delete_present(&state, Place::In("a"), "export-0001").await;
            assert!(store.get("export-0001").await.is_err());
        }
    }

    /// The relay triggers a direct get only for an object the node may read, only within its caps and only to the
    /// node's own inbox.
    #[laravel::test(app = crate::testing::testing)]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_refused_window_never_reaches_the_direct_get() {
        let mut relay = Relay::start().await;
        relay.put("dump-0001", b"SELECT 1;").await;
        relay.put("empty-0001", b"").await;
        relay.put("gone-0001", b"gone").await;
        let store = bucket(&relay.live.hub, relay.bucket.clone()).await.unwrap();
        store.delete("gone-0001").await.unwrap();
        let target = store.info("dump-0001").await.unwrap();
        store.add_link("link-0001", &target).await.unwrap();
        relay.windows().await;

        // Another node's inbox, its orders, and subjects that are no inbox.
        let mut stolen = relay.b.subscribe("_INBOX.b.>").await.unwrap();
        let mut orders = relay
            .live
            .hub
            .subscribe("alt.agent.b.orders")
            .await
            .unwrap();
        relay.live.hub.flush().await.unwrap();
        for reply in [
            "_INBOX.b.x1",
            "alt.agent.b.orders",
            "_INBOX.a",
            "_INBOX.ab.x1",
        ] {
            relay.ask(&read("dump-0001", Some(8), None), reply).await;
        }
        assert_eq!(relay.requested().await, 4);
        assert!(relay.windows().await.is_empty());
        assert!(soon(&mut stolen).await.is_none());
        assert!(soon(&mut orders).await.is_none());

        // Objects the relay refuses or ends itself.
        let mut inbox = relay.a.subscribe("_INBOX.a.raw").await.unwrap();
        let past = object::ReadRequest {
            after: u64::MAX,
            ..read("dump-0001", Some(8), None)
        };
        for (request, status) in [
            (read("absent-0001", Some(8), None), object::MISSING),
            (read("gone-0001", Some(8), None), object::MISSING),
            (read("link-0001", Some(8), None), object::MISSING),
            (read("empty-0001", Some(8), None), object::END),
            (past, object::END),
        ] {
            relay.ask(&request, "_INBOX.a.raw").await;
            let answer = awaited(&mut inbox).await;
            assert_eq!(
                header(&answer, object::STATUS_HEADER).as_deref(),
                Some(status),
                "{request:?}"
            );
        }
        assert!(relay.windows().await.is_empty());

        // What a node asks for never lifts the caps.
        for (batch, max_bytes, caps) in [
            (0, None, (1, 4_194_304)),
            (8, Some(0), (8, 1)),
            (u32::MAX, Some(u64::MAX), (16, 4_194_304)),
        ] {
            relay
                .ask(&read("dump-0001", Some(batch), max_bytes), "_INBOX.a.raw")
                .await;
            let chunk = awaited(&mut inbox).await;
            assert_eq!(&chunk.payload[..], b"SELECT 1;");
            let end = awaited(&mut inbox).await;
            assert_eq!(end.status.map(|s| s.as_u16()), Some(204));
            let windows = relay.windows().await;
            assert_eq!(windows.len(), 1);
            assert_eq!(windows[0].0["batch"], caps.0);
            assert_eq!(windows[0].0["max_bytes"], caps.1);
            assert_eq!(windows[0].1, "_INBOX.a.raw");
        }
    }

    /// Chunks go to the inbox the request names and the relay's own answers to its reply subject. An agent that names no
    /// inbox gets both on its reply subject.
    #[laravel::test(app = crate::testing::testing)]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_window_goes_to_the_named_inbox_and_a_status_to_the_reply_subject() {
        let mut relay = Relay::start().await;
        let data: Vec<u8> = (0..10_000_000u32).map(|i| (i % 251) as u8).collect();
        relay.put("dump-0001", &data).await;
        let mut chunks = relay.a.subscribe("_INBOX.a.chunks").await.unwrap();
        let mut replies = relay.a.subscribe("_INBOX.a.reply").await.unwrap();
        relay.windows().await;

        // Every window of the object, on the inbox that `named` or else the reply subject gives.
        for named in [Some("_INBOX.a.chunks"), None] {
            let (inbox, other) = match named {
                Some(_) => (&mut chunks, &mut replies),
                None => (&mut replies, &mut chunks),
            };
            let mut request = object::ReadRequest {
                inbox: named.map(Into::into),
                ..read("dump-0001", Some(8), None)
            };
            let (mut got, mut windows) = (Vec::new(), 0);
            loop {
                relay.ask(&request, "_INBOX.a.reply").await;
                windows += 1;
                let end = loop {
                    let message = awaited(inbox).await;
                    let Some(seq) = header(&message, "Nats-Sequence") else {
                        break message;
                    };
                    request.after = seq.parse().unwrap();
                    got.extend_from_slice(&message.payload);
                };
                assert_eq!(end.status.map(|s| s.as_u16()), Some(204));
                if header(&end, "Nats-Num-Pending").as_deref() == Some("0") {
                    break;
                }
            }
            assert!(got == data, "{named:?}: {} of {}", got.len(), data.len());
            assert_eq!(windows, 3, "{named:?}");
            assert!(soon(inbox).await.is_none(), "{named:?}");
            assert!(soon(other).await.is_none(), "{named:?}");
        }
        assert_eq!(relay.windows().await.len(), 6);

        // The relay's own answers.
        let past = object::ReadRequest {
            after: u64::MAX,
            ..sent_to("dump-0001", "_INBOX.a.chunks")
        };
        let absent = sent_to("absent-0001", "_INBOX.a.chunks");
        let mut malformed = serde_json::to_value(&absent).unwrap();
        malformed["after"] = "x".into();
        for (request, status) in [
            (serde_json::to_value(&absent).unwrap(), object::MISSING),
            (serde_json::to_value(&past).unwrap(), object::END),
            (malformed, object::FAILED),
        ] {
            let payload = request.to_string().into();
            relay
                .a
                .publish_with_reply("alt.agent.a.object", "_INBOX.a.reply", payload)
                .await
                .unwrap();
            let answer = awaited(&mut replies).await;
            assert_eq!(
                header(&answer, object::STATUS_HEADER).as_deref(),
                Some(status)
            );
        }
        assert!(soon(&mut replies).await.is_none());
        assert!(soon(&mut chunks).await.is_none());
        assert!(relay.windows().await.is_empty());
        assert_eq!(relay.live.violations(), Vec::<String>::new());
    }

    /// A window for a subject outside the node's inbox, or for one too long for a direct get, fails on the reply subject
    /// before any direct get, the relay's own metadata read included. The Hub keeps its connection.
    #[laravel::test(app = crate::testing::testing)]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_window_for_a_refused_target_dispatches_no_direct_get() {
        let mut relay = Relay::start().await;
        relay.put("dump-0001", b"SELECT 1;").await;
        relay.windows().await;
        let mut own = relay.a.subscribe("_INBOX.a.>").await.unwrap();
        let mut stolen = relay.b.subscribe("_INBOX.b.>").await.unwrap();
        relay.b.flush().await.unwrap();
        let connects = || {
            let statistics = relay.live.hub.statistics();
            statistics
                .connects
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        let connected = connects();
        for target in &refused_targets() {
            relay
                .ask(&sent_to("dump-0001", target), "_INBOX.a.reply")
                .await;
            let answer = awaited(&mut own).await;
            assert_eq!(answer.subject.as_str(), "_INBOX.a.reply", "{target:?}");
            assert_eq!(
                header(&answer, object::STATUS_HEADER).as_deref(),
                Some(object::FAILED),
                "{target:?}"
            );
            // `NodeRequests` drops these as reply subjects, so they reach the relay's answer directly.
            let failed = Some(object::FAILED.to_owned());
            assert_eq!(
                refusals(&relay.live.hub, target).await,
                [failed.clone(), failed],
                "{target:?}"
            );
        }
        // A reply subject the node's own request had room for, but a direct get has not.
        let long = inbox_of(longest_target() + 1);
        relay.ask(&read("dump-0001", Some(8), None), &long).await;
        let answer = awaited(&mut own).await;
        assert_eq!(answer.subject.as_str(), long);
        assert_eq!(
            header(&answer, object::STATUS_HEADER).as_deref(),
            Some(object::FAILED)
        );
        relay.live.hub.flush().await.unwrap();
        assert!(soon(&mut relay.gets).await.is_none());
        assert!(soon(&mut own).await.is_none());
        assert!(soon(&mut stolen).await.is_none());

        // Windows the relay grants next, the longest target included, arrive over the same connection.
        for target in ["_INBOX.a.chunks", &inbox_of(longest_target())] {
            relay
                .ask(&sent_to("dump-0001", target), "_INBOX.a.reply")
                .await;
            let chunk = awaited(&mut own).await;
            assert_eq!(chunk.subject.as_str(), target);
            assert_eq!(&chunk.payload[..], b"SELECT 1;");
            let end = awaited(&mut own).await;
            assert_eq!(end.subject.as_str(), target);
            assert_eq!(end.status.map(|s| s.as_u16()), Some(204));
        }
        assert_eq!(connects(), connected);
        let windows = relay.windows().await;
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].1, "_INBOX.a.chunks");
    }
}
