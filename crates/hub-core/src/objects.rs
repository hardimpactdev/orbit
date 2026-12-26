//! The Hub's artifact store: seed archives, database dumps, task bundles, signing and iOS archives, as files under
//! `<data dir>/artifacts`. They move to and from nodes over the bulk lane ([`crate::bulk`]), never through NATS.
//!
//! - [`Place::In`]: what the Hub hands one node. Only that node gets a ticket to read it.
//! - [`Place::Out`]: what one node hands the Hub. The Hub first says which name it expects ([`expect_upload`]); a node
//!   can write nothing else.
//! - [`Place::SeedArchives`]: uploaded seed archives, which no node reads. [`hand_over`] links one into a node's place.
//!
//! A stored artifact never changes: an upload under its name is refused. A write-once name (`macos.app_sign`) is used up
//! by the first ticket that writes to it, also when that upload failed. A deleted upload leaves its name used
//! ([`Store::remove`]), however often and whenever it is deleted.
//!
//! An artifact nobody took expires after a day ([`orbit_bulk::staging::MAX_AGE`]), also on an idle Hub: no ticket is
//! signed for it and nothing opens it, and the hourly sweep ([`crate::bulk::start`]) frees its disk. A deleted name is
//! remembered as long, which is longer than any ticket for it lives.

pub mod screenshots;

use std::collections::HashSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use async_nats::HeaderMap;
use data_encoding::HEXLOWER;
use orbit_bulk::session::{Block, Depot, Sink};
use orbit_bulk::staging::{Incoming, Shelf, Stored};
use orbit_bulk::ticket::{Kind, Mode, Verified};
use orbit_bulk::{Error, code, identity::Principal};
use orbit_proto::{github_credentials, object, subject};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};

use crate::AppState;
use crate::node_requests::{NodeRequest, NodeRequests};

/// How many node requests the Hub answers at once.
const RELAY_CONCURRENCY: usize = 16;

/// The store's directory under the Hub's data directory.
const DIR: &str = "artifacts";
/// In an upload's folder: what the Hub expects there ([`Expectation`]).
const EXPECTED: &str = "expected.json";
/// In the folder of an artifact for a node: its [`Kind`].
const KIND: &str = "kind.json";
/// In an upload's folder: the first upload that wrote there ([`Claim`]).
const CLAIM: &str = "claim.json";
/// In an upload's folder: the Hub deleted the upload. No ticket or expectation opens the name again.
const DELETED: &str = "deleted.json";

/// What a node may write under one name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Expectation {
    kind: Kind,
    limit: u64,
    write_once: bool,
}

/// Which upload a name belongs to.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Claim {
    ticket_id: String,
    artifact: Stored,
}

/// Where an artifact is.
#[derive(Debug, Clone, Copy)]
pub enum Place<'a> {
    In(&'a str),
    Out(&'a str),
    SeedArchives,
}

#[cfg(any(test, feature = "test-fixtures"))]
impl Place<'_> {
    /// The name the fake agent of the tests knows the place by.
    fn bucket(self, prefix: &str) -> String {
        match self {
            Self::In(node) => object::in_bucket(prefix, node),
            Self::Out(node) => object::out_bucket(prefix, node),
            Self::SeedArchives => format!("{prefix}-seed-archives"),
        }
    }
}

/// The artifacts on the Hub's disk.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
    /// The uploads that are being written or expected right now. Two connections never write one file. The lock on it also
    /// orders a deletion against them.
    writing: Arc<Mutex<HashSet<PathBuf>>>,
}

impl Store {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            writing: Arc::default(),
        }
    }

    /// The store beside the database `db_path`.
    pub fn beside(db_path: &Path) -> Self {
        Self::new(db_path.parent().unwrap_or(Path::new("")).join(DIR))
    }

    fn shelf(&self, place: Place<'_>) -> Shelf {
        Shelf::new(match place {
            Place::In(node) => self.root.join("in").join(node),
            Place::Out(node) => self.root.join("out").join(node),
            Place::SeedArchives => self.root.join("seed"),
        })
    }

    /// Writes 1 to `limit` bytes of `data` as artifact `name`. A failed write leaves nothing.
    async fn put(
        &self,
        place: Place<'_>,
        name: &str,
        kind: Kind,
        data: &mut (impl AsyncRead + Unpin),
        limit: u64,
    ) -> Result<Stored, String> {
        self.sweep();
        let draft = self.shelf(place).draft(name).map_err(|e| e.to_string())?;
        write_json(&draft.path().with_file_name(KIND), &kind).map_err(|e| e.to_string())?;
        let failed = |e: std::io::Error| format!("store object {name}: {e}");
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(draft.path())
            .await
            .map_err(failed)?;
        let (mut sha256, mut bytes) = (Sha256::new(), 0u64);
        let mut buffer = vec![0; 256 * 1024];
        loop {
            let n = data.read(&mut buffer).await.map_err(failed)?;
            if n == 0 {
                break;
            }
            bytes += n as u64;
            if bytes > limit {
                break;
            }
            sha256.update(&buffer[..n]);
            file.write_all(&buffer[..n]).await.map_err(failed)?;
        }
        if bytes == 0 || bytes > limit {
            return Err(format!("object {name} must hold 1 to {limit} bytes"));
        }
        file.flush().await.map_err(failed)?;
        let stored = Stored {
            sha256: HEXLOWER.encode(&sha256.finalize()),
            bytes,
        };
        let sealed = stored.clone();
        tokio::task::spawn_blocking(move || draft.seal(&sealed))
            .await
            .map_err(|e| format!("store object {name}: {e}"))?
            .map_err(|e| e.to_string())?;
        Ok(stored)
    }

    /// Expects one upload named `name` from `node`.
    fn expect(&self, node: &str, name: &str, expectation: &Expectation) -> Result<(), Error> {
        self.sweep();
        let shelf = self.shelf(Place::Out(node));
        let _writing = Writing::start(self, shelf.dir(name)?)?;
        if shelf.dir(name)?.exists() {
            return Err(name_used());
        }
        write_json(&shelf.make_dir(name)?.join(EXPECTED), expectation)
    }

    /// What the Hub expects from `node` under `name`, for a ticket to write it.
    pub(crate) fn expected(&self, node: &str, name: &str) -> Result<(Kind, u64, bool), Error> {
        let shelf = self.shelf(Place::Out(node));
        let dir = shelf.dir(name)?;
        if dir.join(DELETED).exists() {
            return Err(name_used());
        }
        let expected: Option<Expectation> = read_json(&dir.join(EXPECTED))?;
        match expected {
            Some(e) if !shelf.expired(name)? => Ok((e.kind, e.limit, e.write_once)),
            _ => Err(Error::refused(
                code::MISSING,
                "the Hub expects no such upload",
            )),
        }
    }

    /// What the Hub keeps for `node` under `name`, for a ticket to read it.
    pub(crate) fn kept(&self, node: &str, name: &str) -> Result<(Kind, Stored), Error> {
        let shelf = self.shelf(Place::In(node));
        let kind = read_json(&shelf.dir(name)?.join(KIND))?;
        kind.zip(shelf.get(name)?)
            .ok_or_else(|| Error::refused(code::MISSING, "the Hub keeps no such artifact"))
    }

    /// Lets `node` read the seed archive `name` too, without copying its bytes.
    fn link_seed(&self, node: &str, name: &str) -> Result<(), Error> {
        let shelf = self.shelf(Place::In(node));
        shelf.link(&self.shelf(Place::SeedArchives), name)?;
        write_json(&shelf.dir(name)?.join(KIND), &Kind::SeedArchive)
    }

    /// Opens the upload `ticket` allows. The first ticket that writes claims the name; the same upload continues it, and
    /// another one is refused once the artifact is stored or its name is write-once.
    fn receive(&self, node: &str, ticket: &Verified, artifact: &Stored) -> Result<Upload, Error> {
        let name = &ticket.artifact_id;
        let shelf = self.shelf(Place::Out(node));
        let dir = shelf.dir(name)?;
        let writing = Writing::start(self, dir.clone())?;
        let (_, limit, write_once) = self.expected(node, name)?;
        if write_once != ticket.write_once || artifact.bytes > limit {
            return Err(Error::refused(
                code::TICKET_INVALID,
                "the ticket is not for the upload the Hub expects",
            ));
        }
        let claim = Claim {
            ticket_id: ticket.ticket_id.clone(),
            artifact: artifact.clone(),
        };
        let earlier: Option<Claim> = read_json(&dir.join(CLAIM))?;
        let stored = shelf.get(name)?;
        let same = earlier.as_ref().is_some_and(|earlier| *earlier == claim);
        if !same && (stored.is_some() || (write_once && earlier.is_some())) {
            return Err(Error::refused(
                code::WRITE_ONCE,
                "another upload used this name; a stored artifact never changes",
            ));
        }
        // The same upload again after its last answer was lost: nothing is written.
        let sink = if same && stored.as_ref() == Some(artifact) {
            shelf.settle(name)?;
            None
        } else if same && write_once && !dir.join("data").exists() {
            return Err(name_used());
        } else {
            if !same {
                write_json(&dir.join(CLAIM), &claim)?;
            }
            Some(shelf.incoming(name, artifact.clone())?)
        };
        Ok(Upload {
            total: artifact.bytes,
            sink,
            writing,
        })
    }

    /// Removes artifact `name`. The name of an upload stays used until the sweep takes it. A connection that writes the
    /// upload right now cannot complete it, and its files go when that connection ends.
    fn remove(&self, place: Place<'_>, name: &str) -> Result<(), Error> {
        let shelf = self.shelf(place);
        if !matches!(place, Place::Out(_)) {
            return shelf.remove(name);
        }
        let dir = shelf.dir(name)?;
        let writing = lock(&self.writing);
        if !dir.exists() {
            return Ok(());
        }
        if !dir.join(DELETED).exists() {
            write_json(&dir.join(DELETED), &())?;
        }
        if writing.contains(&dir) {
            return Ok(());
        }
        clear_deleted(&dir)
    }

    /// Stores `bytes` as if `node` had uploaded them.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn uploaded(&self, node: &str, name: &str, bytes: &[u8]) {
        let draft = self.shelf(Place::Out(node)).draft(name).expect("a draft");
        std::fs::write(draft.path(), bytes).expect("a written draft");
        draft.commit(bytes.len() as u64).expect("a stored upload");
    }

    /// Removes what was kept for or taken from a node that no longer has its name.
    pub fn forget_node(&self, node: &str) {
        for side in ["in", "out"] {
            let dir = self.root.join(side).join(node);
            if let Err(error) = std::fs::remove_dir_all(&dir)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(%error, dir = %dir.display(), "remove a node's artifacts");
            }
        }
    }

    /// Removes what nobody took for a day. Runs before each new artifact, at the Hub's start and every hour.
    pub fn sweep(&self) {
        let mut shelves = vec![self.shelf(Place::SeedArchives)];
        for side in ["in", "out"] {
            let Ok(nodes) = std::fs::read_dir(self.root.join(side)) else {
                continue;
            };
            shelves.extend(nodes.flatten().map(|node| Shelf::new(node.path())));
        }
        for shelf in shelves {
            if let Err(error) = shelf.sweep() {
                tracing::warn!(%error, "sweep the artifact store");
            }
        }
    }
}

fn name_used() -> Error {
    Error::refused(code::WRITE_ONCE, "the name was used before")
}

/// Removes every file of a deleted upload but the mark that it was deleted.
fn clear_deleted(dir: &Path) -> Result<(), Error> {
    let cleared = std::fs::read_dir(dir).and_then(|entries| {
        for entry in entries {
            let entry = entry?;
            if entry.file_name() != DELETED {
                std::fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    });
    cleared.map_err(|e| Error::Local(format!("clear {}: {e}", dir.display())))
}

fn lock(writing: &Mutex<HashSet<PathBuf>>) -> MutexGuard<'_, HashSet<PathBuf>> {
    writing.lock().expect("the upload lock is not poisoned")
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, Error> {
    let failed = |e: String| Error::Local(format!("read {}: {e}", path.display()));
    match std::fs::read(path) {
        Ok(body) => serde_json::from_slice(&body)
            .map(Some)
            .map_err(|e| failed(e.to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(failed(e.to_string())),
    }
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), Error> {
    let failed = |e: String| Error::Local(format!("write {}: {e}", path.display()));
    let body = serde_json::to_vec(value).map_err(|e| failed(e.to_string()))?;
    orbit_atomic_file::publish_file(path, &body, 0o600).map_err(|e| failed(e.to_string()))
}

/// Holds one upload's folder while a connection writes it. When it ends, what was deleted meanwhile goes.
#[derive(Debug)]
struct Writing {
    all: Arc<Mutex<HashSet<PathBuf>>>,
    dir: PathBuf,
}

impl Writing {
    fn start(store: &Store, dir: PathBuf) -> Result<Self, Error> {
        let all = Arc::clone(&store.writing);
        let free = lock(&all).insert(dir.clone());
        if free {
            Ok(Self { all, dir })
        } else {
            Err(Error::refused(
                code::BUSY,
                "another connection still writes this artifact",
            ))
        }
    }
}

impl Drop for Writing {
    fn drop(&mut self) {
        let mut all = lock(&self.all);
        if self.dir.join(DELETED).exists()
            && let Err(error) = clear_deleted(&self.dir)
        {
            tracing::warn!(%error, "a deleted upload stays until it expires");
        }
        all.remove(&self.dir);
    }
}

/// One upload's way into the store.
struct Upload {
    total: u64,
    /// None when the artifact is stored already.
    sink: Option<Incoming>,
    writing: Writing,
}

impl Sink for Upload {
    fn offset(&self) -> u64 {
        self.sink.as_ref().map_or(self.total, Sink::offset)
    }

    fn accept(&mut self, block: Block) -> Result<(), Error> {
        match &mut self.sink {
            Some(sink) => sink.accept(block),
            None => Err(Error::refused(code::WRITE_ONCE, "the artifact is stored")),
        }
    }

    fn finish(&mut self) -> Result<(), Error> {
        let Some(sink) = &mut self.sink else {
            return Ok(());
        };
        // A deletion comes before the artifact is whole, or after: never between the check and the manifest.
        let _ordered = lock(&self.writing.all);
        if self.writing.dir.join(DELETED).exists() {
            return Err(name_used());
        }
        sink.finish()
    }
}

impl Depot for Store {
    fn source(&self, ticket: &Verified) -> Result<(File, Stored), Error> {
        match (&ticket.mode, &ticket.dest) {
            (Mode::HubDownload, Principal::Node(node)) => {
                self.shelf(Place::In(node)).open(&ticket.artifact_id)
            }
            _ => Err(Error::refused(code::WRONG_DIRECTION, "not a Hub download")),
        }
    }

    fn sink(&self, ticket: &Verified, artifact: &Stored) -> Result<Box<dyn Sink>, Error> {
        match (&ticket.mode, &ticket.source) {
            (Mode::HubUpload, Principal::Node(node)) => {
                Ok(Box::new(self.receive(node, ticket, artifact)?))
            }
            _ => Err(Error::refused(code::WRONG_DIRECTION, "not a Hub upload")),
        }
    }
}

/// Lets `node` upload one artifact named `name`, 1 to `limit` bytes. The node asks for its ticket when it has the bytes.
pub async fn expect_upload(
    state: &AppState,
    node: &str,
    name: &str,
    kind: Kind,
    limit: u64,
    write_once: bool,
) -> Result<(), String> {
    #[cfg(any(test, feature = "test-fixtures"))]
    if state.bus.agent().is_some() {
        return Ok(());
    }
    let expectation = Expectation {
        kind,
        limit,
        write_once,
    };
    state
        .artifacts
        .expect(node, name, &expectation)
        .map_err(|e| e.to_string())
}

/// Stores an uploaded seed archive.
pub async fn put_seed_archive(
    state: &AppState,
    name: &str,
    data: &mut (impl AsyncRead + Unpin),
    limit: u64,
) -> Result<(), String> {
    #[cfg(any(test, feature = "test-fixtures"))]
    if let Some(agent) = state.bus.agent() {
        let source = Place::SeedArchives.bucket(&state.subject_prefix);
        let bytes = tokio::io::copy(data, &mut tokio::io::sink())
            .await
            .map_err(|error| error.to_string())?;
        agent.object_moved(format!("{source}: {name} ({bytes} bytes)"));
        return Ok(());
    }
    state
        .artifacts
        .put(Place::SeedArchives, name, Kind::SeedArchive, data, limit)
        .await
        .map(drop)
}

/// Streams 1 to `limit` bytes of `data` to the store as `name`, for `node` to read, and answers its size and SHA-256. A
/// failed write leaves nothing.
pub async fn put_for_node(
    state: &AppState,
    node: &str,
    name: &str,
    kind: Kind,
    data: &mut (impl AsyncRead + Unpin),
    limit: u64,
) -> Result<object::Written, String> {
    if limit == 0 {
        return Err("object transfer limit must be positive".into());
    }
    #[cfg(any(test, feature = "test-fixtures"))]
    if let Some(agent) = state.bus.agent() {
        let target = Place::In(node).bucket(&state.subject_prefix);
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
    let stored = state
        .artifacts
        .put(Place::In(node), name, kind, data, limit)
        .await?;
    Ok(object::Written {
        bytes: stored.bytes,
        sha256: stored.sha256,
    })
}

/// Lets node `to` read the seed archive `name`. The upload stays until [`delete`] takes it; no byte is copied.
pub async fn hand_over_seed(state: &AppState, to: &str, name: &str) -> Result<(), String> {
    #[cfg(any(test, feature = "test-fixtures"))]
    if let Some(agent) = state.bus.agent() {
        let (source, target) = (
            Place::SeedArchives.bucket(&state.subject_prefix),
            Place::In(to).bucket(&state.subject_prefix),
        );
        agent.object_moved(format!("{source} -> {target}: {name}"));
        return Ok(());
    }
    state
        .artifacts
        .link_seed(to, name)
        .map_err(|e| e.to_string())
}

/// An export's size and lowercase hexadecimal SHA-256, as the node that wrote it reported them.
#[derive(Debug, Clone, Copy)]
pub struct Expected<'a> {
    pub bytes: u64,
    pub sha256: &'a str,
}

/// Takes one bounded artifact `node` uploaded. It leaves the store, also when it is refused.
pub async fn take_node_object(
    state: &AppState,
    node: &str,
    name: &str,
    limit: u64,
) -> Result<Vec<u8>, String> {
    let read = read_upload(state, node, name, limit).await;
    delete(state, Place::Out(node), name).await;
    read.map(|(bytes, _)| bytes).map_err(|e| e.to_string())
}

/// The bytes of an upload, checked against the digest it was stored with.
async fn read_upload(
    state: &AppState,
    node: &str,
    name: &str,
    limit: u64,
) -> Result<(Vec<u8>, Stored), TakeVerifiedError> {
    let shelf = state.artifacts.shelf(Place::Out(node));
    let name = name.to_owned();
    tokio::task::spawn_blocking(move || {
        use std::io::Read as _;
        let (file, stored) = shelf
            .open(&name)
            .map_err(|e| TakeVerifiedError::Unavailable(format!("read object {name}: {e}")))?;
        if stored.bytes > limit {
            return Err(TakeVerifiedError::Refused(
                "the node's object exceeds the transfer limit".into(),
            ));
        }
        let mut bytes = Vec::new();
        file.take(limit.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|e| TakeVerifiedError::Unavailable(format!("read object {name}: {e}")))?;
        if bytes.len() as u64 != stored.bytes
            || HEXLOWER.encode(&Sha256::digest(&bytes)) != stored.sha256
        {
            return Err(TakeVerifiedError::Mismatch(format!(
                "object {name} changed in the store"
            )));
        }
        Ok((bytes, stored))
    })
    .await
    .map_err(|e| TakeVerifiedError::Unavailable(e.to_string()))?
}

/// Why [`take_verified_node_object`] rejected an upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TakeVerifiedError {
    /// The node uploaded nothing under the name, or it could not be read.
    Unavailable(String),
    /// The name or size is not allowed.
    Refused(String),
    /// The upload's length or SHA-256 is not the expected one.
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

/// Takes one bounded artifact `node` uploaded and checks its exact length and SHA-256. It leaves the store, also when a
/// check fails.
pub async fn take_verified_node_object(
    state: &AppState,
    node: &str,
    name: &str,
    expected: Expected<'_>,
    limit: u64,
) -> Result<Vec<u8>, TakeVerifiedError> {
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
    if !orbit_bulk::valid_sha256(expected.sha256) {
        return Err(TakeVerifiedError::Refused(
            "expected SHA-256 must be 64 lowercase hexadecimal characters".into(),
        ));
    }
    let matches = |bytes: u64, sha256: &str| {
        bytes == expected.bytes
            && crate::api::constant_time_eq(sha256.as_bytes(), expected.sha256.as_bytes())
    };
    let mismatch = || {
        TakeVerifiedError::Mismatch(format!(
            "object {name} from {node} did not match expected size/digest"
        ))
    };

    #[cfg(any(test, feature = "test-fixtures"))]
    if let Some(agent) = state.bus.agent() {
        let source = Place::Out(node).bucket(&state.subject_prefix);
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
        let sha256 = HEXLOWER.encode(&Sha256::digest(&bytes));
        return if matches(bytes.len() as u64, &sha256) {
            Ok(bytes)
        } else {
            Err(mismatch())
        };
    }

    let read = read_upload(state, node, name, limit).await;
    delete(state, Place::Out(node), name).await;
    let (bytes, stored) = read?;
    if matches(stored.bytes, &stored.sha256) {
        Ok(bytes)
    } else {
        Err(mismatch())
    }
}

/// Deletes artifact `name` from `place`; a failure is only logged, as the artifact expires after a day anyway.
pub async fn delete(state: &AppState, place: Place<'_>, name: &str) {
    #[cfg(any(test, feature = "test-fixtures"))]
    if let Some(agent) = state.bus.agent() {
        let source = place.bucket(&state.subject_prefix);
        agent.delete_object(&source, name);
        agent.object_moved(format!("{source} -> deleted: {name}"));
        return;
    }
    if let Err(err) = state.artifacts.remove(place, name) {
        tracing::warn!(%err, object = name, "object delete failed; it expires in a day");
    }
}

/// Answers the nodes' requests for bulk certificates and tickets and for GitHub credentials, on the subscription
/// [`node_requests`] made.
pub async fn serve_node_requests(
    state: AppState,
    credentials: Credentials,
    requests: NodeRequests,
) -> anyhow::Result<()> {
    relay(Some(&state), &state.github_api, credentials, requests).await
}

pub async fn node_requests(
    nats: &async_nats::Client,
    prefix: &str,
) -> anyhow::Result<NodeRequests> {
    NodeRequests::subscribe(nats, subject::object_read_all(prefix)).await
}

pub async fn relay(
    state: Option<&AppState>,
    github_api: &str,
    credentials: Credentials,
    mut requests: NodeRequests,
) -> anyhow::Result<()> {
    requests
        .serve(RELAY_CONCURRENCY, |request| async move {
            let (headers, payload) = answer(state, github_api, credentials, &request).await?;
            request.reply.with_headers(headers, payload).await
        })
        .await;
    anyhow::bail!("node relay subscription ended")
}

/// The headers and bytes for a validated node request.
pub async fn answer(
    state: Option<&AppState>,
    github_api: &str,
    credentials: Credentials,
    msg: &NodeRequest,
) -> anyhow::Result<(HeaderMap, axum::body::Bytes)> {
    let node = &msg.node;
    let mut headers = HeaderMap::new();
    if let Some(version) = msg
        .headers
        .as_ref()
        .and_then(|headers| headers.get(github_credentials::REQUEST_HEADER))
    {
        let response = match (
            version.as_str() == github_credentials::VERSION,
            serde_json::from_slice::<github_credentials::Request>(&msg.payload),
        ) {
            (true, Ok(request)) => credentials(github_api, node, request).await,
            _ => github_credentials::Reply::Unavailable,
        };
        headers.insert(
            github_credentials::REQUEST_HEADER,
            github_credentials::VERSION,
        );
        return Ok((headers, serde_json::to_vec(&response)?.into()));
    }
    let state = state.ok_or_else(|| anyhow::anyhow!("no artifact store answers {node}"))?;
    let reply = crate::bulk::answer(state, node, &msg.payload).await;
    Ok((headers, serde_json::to_vec(&reply)?.into()))
}

pub type Credentials = for<'a> fn(
    &'a str,
    &'a str,
    github_credentials::Request,
) -> futures::future::BoxFuture<'a, github_credentials::Reply>;

#[cfg(test)]
mod tests;
