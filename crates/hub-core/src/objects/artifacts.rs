//! The Hub's artifact store for the bulk lane ([`crate::bulk`]): files under `<data dir>/artifacts`, never in NATS. A
//! transfer with a node that is not ready for the lane uses the NATS object buckets of [`super`].
//!
//! A node's artifacts are under its identity, also while its agent still has a name on NATS. Only those that a Hub from before the
//! identities kept are under that name, until the node gives it up ([`Store::adopt_node`]).
//!
//! - [`Place::In`]: what the Hub hands one node. Only that node gets a ticket to read it.
//! - [`Place::Out`]: what one node hands the Hub. The Hub first says which name it expects ([`Store::expect`]); a node
//!   can write nothing else.
//! - [`Place::SeedArchives`]: uploaded seed archives, which no node reads. [`Store::link_seed`] links one into a node's
//!   place.
//!
//! A stored artifact never changes: an upload under its name is refused. A write-once name is used up by the first ticket
//! that writes to it, also when that upload failed. A deleted upload leaves its name used ([`Store::remove`]), however
//! often and whenever it is deleted.
//!
//! What the Hub writes itself leaves nothing when it fails. An upload that breaks off keeps its checked blocks, so the
//! node can go on, but it is no artifact: nothing opens it, and it goes with the name.
//!
//! An artifact nobody took expires after a day ([`orbit_bulk::staging::MAX_AGE`]), a partial one too, also on an idle
//! Hub: no ticket is signed for it and nothing opens it, and the hourly sweep ([`crate::bulk::serve`]) frees its disk. A
//! deleted name is remembered as long, which is longer than any ticket for it lives.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard};

use data_encoding::HEXLOWER;
use orbit_bulk::session::{Block, Depot, Sink};
use orbit_bulk::staging::{Incoming, Shelf, Stored};
use orbit_bulk::ticket::{Kind, Mode, Verified};
use orbit_bulk::{Error, code, identity::Principal};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};

use super::Place;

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

/// The artifacts on the Hub's disk.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
    /// The uploads that are being written or expected right now. Two connections never write one file. The lock on it also
    /// orders a deletion against them.
    writing: Arc<Mutex<HashSet<PathBuf>>>,
    /// The nodes that a Hub from before the identities knew, by their names on NATS, until nothing is left under those.
    names: Arc<RwLock<HashMap<String, Named>>>,
}

/// A node with a name on NATS.
#[derive(Debug, Clone)]
struct Named {
    id: String,
    /// Tickets may name the node by it. A node that gives it up is only its identity there.
    open: bool,
}

type Names = HashMap<String, Named>;

impl Store {
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            writing: Arc::default(),
            names: Arc::default(),
        }
    }

    /// The store beside the database `db_path`.
    #[must_use]
    pub fn beside(db_path: &Path) -> Self {
        Self::new(db_path.parent().unwrap_or(Path::new("")).join(DIR))
    }

    /// The node `id` has the `name` on NATS, under which a Hub from before the identities may have kept its artifacts: they are found
    /// there too until [`Self::adopt_node`]. With `open`, so are they for tickets that name the node by it.
    pub(crate) fn know_name(&self, name: &str, id: &str, open: bool) {
        let named = Named {
            id: id.to_owned(),
            open,
        };
        let mut names = self.names.write().unwrap_or_else(PoisonError::into_inner);
        names.insert(name.to_owned(), named);
    }

    /// No ticket that names the node `id` as `name` opens anything any more. What is under the name is still found for the identity.
    pub(crate) fn close_name(&self, name: &str, id: &str) {
        self.know_name(name, id, false);
    }

    fn names(&self) -> RwLockReadGuard<'_, Names> {
        self.names.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Where the store keeps its files.
    #[cfg(test)]
    pub(crate) fn test_root(&self) -> &Path {
        &self.root
    }

    /// The shelf that has the folder of artifact `name` of `place`, which names a node by its identity: the one of the identity, where
    /// this Hub puts everything, or else the one of the name that the node still has. The names stay as they are while the caller has
    /// them, and so does the shelf.
    fn shelf_with(&self, names: &Names, place: Place<'_>, name: &str) -> Shelf {
        let own = self.shelf(place);
        let has = |shelf: &Shelf| shelf.dir(name).is_ok_and(|dir| dir.exists());
        if has(&own) {
            return own;
        }
        self.former_shelf(names, place).filter(has).unwrap_or(own)
    }

    /// The shelf that `place` was for a Hub from before the identities, while its node still has a name.
    fn former_shelf(&self, names: &Names, place: Place<'_>) -> Option<Shelf> {
        let former = |id: &str| {
            let mut named = names.iter();
            named.find_map(|(name, named)| (named.id == id).then_some(name.as_str()))
        };
        let former = match place {
            Place::In(id) => former(id).map(Place::In),
            Place::Out(id) => former(id).map(Place::Out),
            Place::SeedArchives => None,
        };
        former.map(|place| self.shelf(place))
    }

    fn shelf(&self, place: Place<'_>) -> Shelf {
        Shelf::new(match place {
            Place::In(node) => self.root.join("in").join(node),
            Place::Out(node) => self.root.join("out").join(node),
            Place::SeedArchives => self.root.join("seed"),
        })
    }

    /// Writes 1 to `limit` bytes of `data` as artifact `name`, in place of an earlier one. A write that fails or is given
    /// up leaves nothing.
    ///
    /// # Errors
    /// [`code::TOO_LARGE`] for no bytes or more than `limit`, [`code::BUSY`] while another write of `name` runs, or
    /// [`Error::Local`] when `data` or the disk fails.
    pub async fn put(
        &self,
        place: Place<'_>,
        name: &str,
        kind: Kind,
        data: &mut (impl AsyncRead + Unpin),
        limit: u64,
    ) -> Result<Stored, Error> {
        let (store, shelf, named) = (self.clone(), self.shelf(place), name.to_owned());
        let (writing, draft) = blocking(move || {
            store.sweep();
            let writing = Writing::start(&store, shelf.dir(&named)?)?;
            let draft = shelf.draft(&named)?;
            write_json(&draft.path().with_file_name(KIND), &kind)?;
            Ok((writing, draft))
        })
        .await?;
        let failed = |e: std::io::Error| Error::Local(format!("store artifact {name}: {e}"));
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
            return Err(Error::refused(
                code::TOO_LARGE,
                format_args!("artifact {name} must hold 1 to {limit} bytes"),
            ));
        }
        file.flush().await.map_err(failed)?;
        let stored = Stored {
            sha256: HEXLOWER.encode(&sha256.finalize()),
            bytes,
        };
        blocking(move || {
            draft.seal(&stored)?;
            drop(writing);
            Ok(stored)
        })
        .await
    }

    /// Lets `node` upload one artifact named `name`, 1 to `limit` bytes. The node asks for its ticket when it has the bytes.
    ///
    /// # Errors
    /// [`code::WRITE_ONCE`] when the name was used before, or [`Error::Local`].
    pub fn expect(
        &self,
        node: &str,
        name: &str,
        kind: Kind,
        limit: u64,
        write_once: bool,
    ) -> Result<(), Error> {
        self.sweep();
        let shelf = self.shelf(Place::Out(node));
        let _writing = Writing::start(self, shelf.dir(name)?)?;
        if (self
            .shelf_with(&self.names(), Place::Out(node), name)
            .dir(name)?)
        .exists()
        {
            return Err(name_used());
        }
        let expectation = Expectation {
            kind,
            limit,
            write_once,
        };
        write_json(&shelf.make_dir(name)?.join(EXPECTED), &expectation)
    }

    /// Takes the artifact `node` uploaded as `name`, at most `limit` bytes, checked against the digest it was stored with.
    /// It leaves the store, also when it is refused.
    ///
    /// # Errors
    /// [`code::MISSING`] when no whole upload is there, [`code::TOO_LARGE`], [`code::DIGEST_MISMATCH`] when the disk
    /// changed it, or [`Error::Local`].
    pub async fn take(
        &self,
        node: &str,
        name: &str,
        limit: u64,
    ) -> Result<(Vec<u8>, Stored), Error> {
        let (store, node, name) = (self.clone(), node.to_owned(), name.to_owned());
        blocking(move || {
            let place = Place::Out(&node);
            let taken = read_whole(
                &store.shelf_with(&store.names(), place, &name),
                &name,
                limit,
            );
            if let Err(error) = store.remove(place, &name) {
                tracing::warn!(%error, artifact = %name, "a taken artifact stays until it expires");
            }
            taken
        })
        .await
    }

    /// What the Hub expects from `node` under `name`, for a ticket to write it.
    pub(crate) fn expected(&self, node: &str, name: &str) -> Result<(Kind, u64, bool), Error> {
        expected_on(
            &self.shelf_with(&self.names(), Place::Out(node), name),
            name,
        )
    }

    /// What the Hub keeps for `node` under `name`, for a ticket to read it.
    pub(crate) fn kept(&self, node: &str, name: &str) -> Result<(Kind, Stored), Error> {
        let names = self.names();
        let shelf = self.shelf_with(&names, Place::In(node), name);
        let kind = read_json(&shelf.dir(name)?.join(KIND))?;
        kind.zip(shelf.get(name)?)
            .ok_or_else(|| Error::refused(code::MISSING, "the Hub keeps no such artifact"))
    }

    /// Opens the whole artifact `name` for the Hub itself.
    ///
    /// # Errors
    /// [`code::MISSING`] when it is absent, incomplete or expired, or [`Error::Local`].
    pub fn open(&self, place: Place<'_>, name: &str) -> Result<(File, Stored), Error> {
        self.shelf_with(&self.names(), place, name).open(name)
    }

    /// Stores `bytes` as if `node` had uploaded them under the name the Hub expects.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn uploaded(&self, node: &str, name: &str, bytes: &[u8]) {
        self.expected(node, name).expect("an expected upload");
        let stored = Stored {
            sha256: HEXLOWER.encode(&Sha256::digest(bytes)),
            bytes: bytes.len() as u64,
        };
        let shelf = self.shelf_with(&self.names(), Place::Out(node), name);
        let mut upload = shelf.incoming(name, stored).expect("a new upload");
        upload
            .accept(Block::new(bytes.to_vec()))
            .and_then(|()| upload.finish())
            .expect("a stored upload");
    }

    /// Lets `node` read the seed archive `name` too, without copying its bytes.
    ///
    /// # Errors
    /// [`code::MISSING`] when there is no such archive, or [`Error::Local`].
    pub fn link_seed(&self, node: &str, name: &str) -> Result<(), Error> {
        let shelf = self.shelf(Place::In(node));
        shelf.link(&self.shelf(Place::SeedArchives), name)?;
        write_json(&shelf.dir(name)?.join(KIND), &Kind::SeedArchive)
    }

    /// [`Self::receive_with`] for a caller that has not looked at the names.
    #[cfg(test)]
    fn receive(&self, node: &str, ticket: &Verified, artifact: &Stored) -> Result<Upload, Error> {
        self.receive_with(&self.names(), node, ticket, artifact)
    }

    /// Opens the upload `ticket` allows. The first ticket that writes claims the name; the same upload continues it, and
    /// another one is refused once the artifact is stored or its name is write-once.
    fn receive_with(
        &self,
        names: &Names,
        node: &str,
        ticket: &Verified,
        artifact: &Stored,
    ) -> Result<Upload, Error> {
        let name = &ticket.artifact_id;
        let shelf = self.shelf_with(names, Place::Out(node), name);
        let dir = shelf.dir(name)?;
        let writing = Writing::start(self, dir.clone())?;
        let (_, limit, write_once) = expected_on(&shelf, name)?;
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
    /// upload right now cannot complete it, and its files go when that connection ends. One that an earlier Hub kept under the node's
    /// name goes with it, also when this Hub stored it for the identity since.
    ///
    /// # Errors
    /// [`Error::Local`].
    pub fn remove(&self, place: Place<'_>, name: &str) -> Result<(), Error> {
        let names = self.names();
        for shelf in [self.former_shelf(&names, place), Some(self.shelf(place))]
            .into_iter()
            .flatten()
        {
            if matches!(place, Place::Out(_)) {
                self.delete_upload(&shelf.dir(name)?)?;
            } else {
                shelf.remove(name)?;
            }
        }
        Ok(())
    }

    /// Deletes the upload in `dir` if there is one, and keeps its name used.
    fn delete_upload(&self, dir: &Path) -> Result<(), Error> {
        let writing = lock(&self.writing);
        if !dir.exists() {
            return Ok(());
        }
        if !dir.join(DELETED).exists() {
            write_json(&dir.join(DELETED), &())?;
        }
        if writing.contains(dir) {
            return Ok(());
        }
        clear_deleted(dir)
    }

    /// Removes what was kept for or taken from a node that is gone.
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

    /// Moves what an earlier Hub kept under a node's `name` to its identity `id`, so that nothing is left of the name. What is not
    /// there is skipped, so a repeat goes on where the one before failed. Until it is done, both are found for the identity.
    ///
    /// # Errors
    /// [`code::BUSY`] while an upload still goes to the name, or [`Error::Local`]. Something may be left then.
    pub(crate) fn adopt_node(&self, name: &str, id: &str) -> Result<(), Error> {
        // Whoever looks for one of them waits, and finds it where it is then.
        let mut names = self.names.write().unwrap_or_else(PoisonError::into_inner);
        let former = self.root.join("out").join(name);
        if lock(&self.writing)
            .iter()
            .any(|dir| dir.starts_with(&former))
        {
            return Err(Error::refused(
                code::BUSY,
                "a connection still writes an artifact of the node",
            ));
        }
        for side in ["in", "out"] {
            let (from, to) = (
                self.root.join(side).join(name),
                self.root.join(side).join(id),
            );
            let moved = std::fs::read_dir(&from).and_then(|entries| {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&to)?;
                for entry in entries {
                    let entry = entry?;
                    let target = to.join(entry.file_name());
                    if target.exists() {
                        // The present Hub wrote it since.
                        std::fs::remove_dir_all(entry.path())?;
                    } else {
                        std::fs::rename(entry.path(), target)?;
                    }
                }
                File::open(&to)?.sync_all()?;
                std::fs::remove_dir(&from)
            });
            if let Err(error) = moved
                && from.exists()
            {
                return Err(Error::Local(format!("move {}: {error}", from.display())));
            }
        }
        names.remove(name);
        Ok(())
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

/// Runs `work`, which touches files, on a blocking thread.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|e| Err(Error::Local(format!("an artifact task ended: {e}"))))
}

fn read_whole(shelf: &Shelf, name: &str, limit: u64) -> Result<(Vec<u8>, Stored), Error> {
    let (file, stored) = shelf.open(name)?;
    if stored.bytes > limit {
        return Err(Error::refused(
            code::TOO_LARGE,
            format_args!("artifact {name} holds more than {limit} bytes"),
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| Error::Local(format!("read artifact {name}: {e}")))?;
    if bytes.len() as u64 != stored.bytes
        || HEXLOWER.encode(&Sha256::digest(&bytes)) != stored.sha256
    {
        return Err(Error::refused(
            code::DIGEST_MISMATCH,
            format_args!("artifact {name} changed in the store"),
        ));
    }
    Ok((bytes, stored))
}

/// What the Hub expects as upload `name` on `shelf`.
fn expected_on(shelf: &Shelf, name: &str) -> Result<(Kind, u64, bool), Error> {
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

/// The identity of the node that a ticket names as `principal`: its identity, or the name it still has on NATS.
///
/// # Errors
/// [`code::MISSING`] for a name that its node gave up: there is nothing for it.
fn identity_of<'a>(names: &'a Names, principal: &'a str) -> Result<&'a str, Error> {
    match names.get(principal) {
        Some(named) if named.open => Ok(&named.id),
        Some(_) => Err(Error::refused(code::MISSING, "the node gave this name up")),
        None => Ok(principal),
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
                let names = self.names();
                let place = Place::In(identity_of(&names, node)?);
                let name = &ticket.artifact_id;
                self.shelf_with(&names, place, name).open(name)
            }
            _ => Err(Error::refused(code::WRONG_DIRECTION, "not a Hub download")),
        }
    }

    fn sink(&self, ticket: &Verified, artifact: &Stored) -> Result<Box<dyn Sink>, Error> {
        match (&ticket.mode, &ticket.source) {
            (Mode::HubUpload, Principal::Node(node)) => {
                let names = self.names();
                let node = identity_of(&names, node)?;
                Ok(Box::new(self.receive_with(&names, node, ticket, artifact)?))
            }
            _ => Err(Error::refused(code::WRONG_DIRECTION, "not a Hub upload")),
        }
    }
}

#[cfg(test)]
mod tests;
