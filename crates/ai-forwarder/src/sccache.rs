//! The node's compiler cache: `sccache`'s `WebDAV` storage at `/sccache/<key>` on the services door.
//!
//! Every entry is one file `<root>/<bucket>/<key>`. The door picks the [`SccacheBucket`] by who asks, and no request can
//! name one, so containers that do not trust each other never see or change each other's compiled code. All buckets
//! share one limit. Two proxies serve the same folder while one hands over to the next, so
//! nothing about it lives in memory only:
//!
//! - An upload is `<root>/.tmp/<pid>-<seq>.tmp` until a rename publishes it. Its file length is its reservation, set
//!   before the first byte arrives, so every process sees the space an upload will take.
//! - `<root>/.quota.lock` holds the bytes in use, reservations included. Every change to the folder runs under an
//!   exclusive `flock` of it. A crash can leave the number wrong, never the files: [`SccacheCache::reconcile`] counts
//!   again when a proxy starts, and so does every eviction.

use std::{
    ffi::OsStr,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, ErrorKind},
    os::unix::fs::{DirBuilderExt as _, FileExt as _, MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use http_body_util::{BodyExt as _, StreamBody};
use hyper::{
    Method, Response, StatusCode,
    body::{Bytes, Frame},
    header::{self, HeaderValue},
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::http::{Body, full, refusal};

/// The most bytes the folder may hold on disk, uploads in progress included.
const CAPACITY: u64 = 20 * 1024 * 1024 * 1024;
/// The largest entry.
const MAX_ENTRY: u64 = 256 * 1024 * 1024;
/// How long an upload's body may take.
const PUT_TIMEOUT: Duration = Duration::from_secs(120);
/// A read marks its entry as used at most this often.
const TOUCH_AFTER: Duration = Duration::from_secs(600);
/// What an upload of unknown length reserves at a time.
const RESERVE_STEP: u64 = 8 * 1024 * 1024;
/// Disk space comes in blocks, so an empty entry is not free either.
const BLOCK: u64 = 4096;
const READ_CHUNK: usize = 64 * 1024;

const STAGING: &str = ".tmp";
const QUOTA: &str = ".quota.lock";
/// `sccache` probes its storage with this entry. The one at the top of each bucket is never evicted.
const PROBE: &str = ".sccache_check";
const MAX_SEGMENTS: usize = 8;
const MAX_KEY: usize = 256;

/// The disk space an entry of `length` bytes counts for.
fn charge(length: u64) -> u64 {
    length.max(1).div_ceil(BLOCK).saturating_mul(BLOCK)
}

fn length(bytes: usize) -> u64 {
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

/// Which containers share an entry. A bucket is a folder of its own, chosen by the door for every request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SccacheBucket {
    /// For development containers without guest restrictions.
    Unrestricted,
    /// For restricted clones: the Instances of tasks and Schedule runs.
    Restricted,
}

impl SccacheBucket {
    fn folder(self) -> &'static str {
        match self {
            Self::Unrestricted => "unrestricted",
            Self::Restricted => "restricted",
        }
    }
}

/// An entry's path below the root: its bucket, then the name the client gave it, checked. That name is a relative path of
/// plain segments that names nothing of the cache's own.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Key(String);

impl Key {
    /// `None` for a name no entry can have. Percent-encoding is refused, never decoded.
    fn parse(bucket: SccacheBucket, raw: &str) -> Option<Self> {
        let plain = |segment: &str| {
            !matches!(segment, "" | "." | ".." | STAGING | QUOTA)
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        };
        (raw.len() <= MAX_KEY
            && raw.split('/').count() <= MAX_SEGMENTS
            && raw.split('/').all(plain))
        .then(|| Self(format!("{}/{raw}", bucket.folder())))
    }

    /// Every folder above the entry, from the top.
    fn folders<'a>(&'a self, root: &'a Path) -> impl Iterator<Item = PathBuf> + 'a {
        self.0
            .match_indices('/')
            .map(|(at, _)| root.join(&self.0[..at]))
    }

    fn path(&self, root: &Path) -> PathBuf {
        root.join(&self.0)
    }
}

/// The compiler cache in one folder, shared with every other proxy process that serves it.
#[derive(Debug, Clone)]
pub struct SccacheCache(Arc<Store>);

#[derive(Debug)]
struct Store {
    root: PathBuf,
    capacity: u64,
    max_entry: u64,
    put_timeout: Duration,
    sequence: AtomicU64,
}

/// Whether the peer of a request may use the compiler cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SccachePeer {
    /// A development container, with the bucket it shares.
    Allowed(SccacheBucket),
    /// Any other peer.
    Denied,
    /// The node could not read its container state.
    Unavailable,
}

impl SccacheCache {
    /// The cache in `root`, a folder this process may write to.
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self(Arc::new(Store {
            root,
            capacity: CAPACITY,
            max_entry: MAX_ENTRY,
            put_timeout: PUT_TIMEOUT,
            sequence: AtomicU64::new(0),
        }))
    }

    #[cfg(test)]
    fn with_limits(root: PathBuf, capacity: u64, max_entry: u64, put_timeout: Duration) -> Self {
        Self(Arc::new(Store {
            root,
            capacity,
            max_entry,
            put_timeout,
            sequence: AtomicU64::new(0),
        }))
    }

    /// Counts what the folder holds, removes uploads a stopped proxy left behind and evicts what is over the limit.
    /// It blocks: a full cache is a large folder.
    pub(crate) fn reconcile(&self) {
        let result = self.0.lock().and_then(|mut quota| {
            let used = quota.make_room(0)?;
            quota.set(used)
        });
        if let Err(error) = result {
            tracing::warn!(%error, "count the compiler cache");
        }
    }

    /// Answers one request of a peer that may use `bucket`. `raw` is what follows `/sccache/`.
    pub(crate) async fn serve<B>(
        &self,
        bucket: SccacheBucket,
        method: &Method,
        raw: &str,
        body: B,
    ) -> Response<Body>
    where
        B: hyper::body::Body<Data = Bytes> + Unpin,
    {
        if ![Method::GET, Method::HEAD, Method::PUT, Method::DELETE].contains(method) {
            let mut response =
                refusal(StatusCode::METHOD_NOT_ALLOWED, "sccache_method_not_allowed");
            response.headers_mut().insert(
                header::ALLOW,
                HeaderValue::from_static("GET, HEAD, PUT, DELETE"),
            );
            return response;
        }
        let Some(key) = Key::parse(bucket, raw) else {
            return refusal(StatusCode::BAD_REQUEST, "invalid_sccache_key");
        };
        let answer = match *method {
            Method::PUT => self.put(key, body).await,
            Method::DELETE => self.delete(key).await,
            _ => self.get(key, method).await,
        };
        answer.unwrap_or_else(|error| {
            tracing::warn!(%error, "compiler cache");
            refusal(StatusCode::INTERNAL_SERVER_ERROR, "sccache_unavailable")
        })
    }

    async fn get(&self, key: Key, method: &Method) -> io::Result<Response<Body>> {
        let store = Arc::clone(&self.0);
        let Some((file, length)) = blocking(move || store.open(&key)).await? else {
            return Ok(refusal(StatusCode::NOT_FOUND, "sccache_entry_not_found"));
        };
        let mut response = Response::new(if *method == Method::HEAD {
            full(Bytes::new())
        } else {
            contents(file, length)
        });
        let headers = response.headers_mut();
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        Ok(response)
    }

    async fn put<B>(&self, key: Key, mut body: B) -> io::Result<Response<Body>>
    where
        B: hyper::body::Body<Data = Bytes> + Unpin,
    {
        let limit = self.0.max_entry;
        let hint = body.size_hint();
        if hint.lower() > limit {
            return Ok(Refused::TooLarge.response());
        }
        let store = Arc::clone(&self.0);
        let reserve = hint.exact().unwrap_or(0);
        let Some((mut upload, file)) = blocking(move || Upload::begin(&store, reserve)).await?
        else {
            return Ok(Refused::Full.response());
        };
        let mut file = tokio::fs::File::from_std(file);
        let received = tokio::time::timeout(self.0.put_timeout, async {
            let mut written = 0;
            while let Some(frame) = body.frame().await {
                let Ok(frame) = frame else {
                    return Ok(Err(Refused::Broken));
                };
                let Ok(data) = frame.into_data() else {
                    continue;
                };
                written += length(data.len());
                if written > limit {
                    return Ok(Err(Refused::TooLarge));
                }
                if written > upload.reserved {
                    let wanted = written.next_multiple_of(RESERVE_STEP).min(limit);
                    let grown;
                    (upload, grown) = blocking(move || {
                        let grown = upload.grow(wanted)?;
                        Ok((upload, grown))
                    })
                    .await?;
                    if !grown {
                        return Ok(Err(Refused::Full));
                    }
                }
                file.write_all(&data).await?;
            }
            file.flush().await?;
            io::Result::Ok(Ok((upload, written)))
        })
        .await;
        // Every other way out drops the upload, which gives its space back.
        let (upload, written) = match received {
            Ok(received) => match received? {
                Ok(done) => done,
                Err(refused) => return Ok(refused.response()),
            },
            Err(_) => return Ok(Refused::Slow.response()),
        };
        Ok(
            match blocking(move || upload.commit(&key, written)).await? {
                Some(status) => empty(status),
                None => refusal(StatusCode::CONFLICT, "sccache_key_conflict"),
            },
        )
    }

    async fn delete(&self, key: Key) -> io::Result<Response<Body>> {
        let store = Arc::clone(&self.0);
        Ok(if blocking(move || store.delete(&key)).await? {
            empty(StatusCode::NO_CONTENT)
        } else {
            refusal(StatusCode::NOT_FOUND, "sccache_entry_not_found")
        })
    }
}

/// Why an upload is not kept.
#[derive(Debug, Clone, Copy)]
enum Refused {
    TooLarge,
    Slow,
    Full,
    Broken,
}

impl Refused {
    fn response(self) -> Response<Body> {
        let (status, code) = match self {
            Self::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "sccache_entry_too_large"),
            Self::Slow => (StatusCode::REQUEST_TIMEOUT, "request_body_timeout"),
            Self::Full => (StatusCode::INSUFFICIENT_STORAGE, "sccache_full"),
            Self::Broken => (StatusCode::BAD_REQUEST, "invalid_sccache_body"),
        };
        let mut response = refusal(status, code);
        // The rest of the body is still on its way.
        response
            .headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
        response
    }
}

fn empty(status: StatusCode) -> Response<Body> {
    let mut response = Response::new(full(Bytes::new()));
    *response.status_mut() = status;
    response
}

/// The first `length` bytes of `file`, read as the peer takes them.
fn contents(file: File, length: u64) -> Body {
    let file = tokio::fs::File::from_std(file).take(length);
    let chunks = futures::stream::try_unfold(file, |mut file| async move {
        let mut chunk = vec![0; READ_CHUNK];
        let read = file.read(&mut chunk).await?;
        chunk.truncate(read);
        io::Result::Ok((read > 0).then(|| (Frame::data(Bytes::from(chunk)), file)))
    });
    StreamBody::new(chunks).boxed_unsync()
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(io::Error::other)?
}

/// `None` when nothing is there: also a file where the path needs a folder, and a link where it ends.
fn present<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                || error.raw_os_error() == Some(libc::ELOOP) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

impl Store {
    /// The entry's file, when it is a regular file under real folders only.
    fn find(&self, key: &Key) -> io::Result<Option<fs::Metadata>> {
        for folder in key.folders(&self.root) {
            if !present(fs::symlink_metadata(folder))?.is_some_and(|meta| meta.is_dir()) {
                return Ok(None);
            }
        }
        let meta = present(fs::symlink_metadata(key.path(&self.root)))?;
        Ok(meta.filter(fs::Metadata::is_file))
    }

    fn open(&self, key: &Key) -> io::Result<Option<(File, u64)>> {
        if self.find(key)?.is_none() {
            return Ok(None);
        }
        let opened = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(key.path(&self.root));
        let Some(file) = present(opened)? else {
            return Ok(None);
        };
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Ok(None);
        }
        // The eviction order is the modification time. An entry that cannot be marked is still a hit.
        let now = SystemTime::now();
        if now
            .duration_since(meta.modified()?)
            .is_ok_and(|age| age >= TOUCH_AFTER)
            && let Err(error) = file.set_modified(now)
        {
            tracing::debug!(%error, "mark a compiler cache entry as used");
        }
        Ok(Some((file, meta.len())))
    }

    fn delete(&self, key: &Key) -> io::Result<bool> {
        let mut quota = self.lock()?;
        let Some(meta) = self.find(key)? else {
            return Ok(false);
        };
        let used = quota.used()?;
        let path = key.path(&self.root);
        fs::remove_file(&path)?;
        self.prune_folders(&path);
        quota.set(used.saturating_sub(charge(meta.len())))?;
        Ok(true)
    }

    /// Removes the folders above `path` that are empty now. The caller holds the lock, so no upload needs them.
    fn prune_folders(&self, path: &Path) {
        for folder in path.ancestors().skip(1) {
            if folder == self.root || fs::remove_dir(folder).is_err() {
                return;
            }
        }
    }

    /// Takes the folder's lock, and makes the folder's own files when they are gone.
    fn lock(&self) -> io::Result<Quota<'_>> {
        let path = self.root.join(QUOTA);
        loop {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(self.root.join(STAGING))?;
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)?;
            file.lock()?;
            // A role change can empty the folder. A lock on the file it removed excludes nobody.
            let held = file.metadata()?;
            if present(fs::symlink_metadata(&path))?
                .is_some_and(|now| (now.dev(), now.ino()) == (held.dev(), held.ino()))
            {
                return Ok(Quota { store: self, file });
            }
        }
    }
}

/// The folder's exclusive lock, and the count it guards.
struct Quota<'a> {
    store: &'a Store,
    file: File,
}

/// What a walk of the folder found.
struct Contents {
    used: u64,
    /// What may be evicted: when it was last used, what it counts for and its path.
    entries: Vec<(SystemTime, u64, PathBuf)>,
}

impl Quota<'_> {
    fn used(&self) -> io::Result<u64> {
        let mut text = [0; 20];
        let recorded = self
            .file
            .read_exact_at(&mut text, 0)
            .ok()
            .and_then(|()| std::str::from_utf8(&text).ok()?.parse().ok());
        match recorded {
            Some(used) => Ok(used),
            None => Ok(self.walk()?.used),
        }
    }

    fn set(&mut self, used: u64) -> io::Result<()> {
        self.file.write_all_at(format!("{used:020}").as_bytes(), 0)
    }

    /// Counts `bytes` as used if they fit, after an eviction when that is what it takes.
    fn reserve(&mut self, bytes: u64) -> io::Result<bool> {
        let capacity = self.store.capacity;
        let mut used = self.used()?;
        if used.saturating_add(bytes) > capacity {
            used = self.make_room(bytes)?;
        }
        let fits = used.saturating_add(bytes) <= capacity;
        self.set(if fits { used + bytes } else { used })?;
        Ok(fits)
    }

    /// Counts the folder again and, when `bytes` more would not fit, evicts the least recently used entries until the
    /// folder is at 90% with them. It evicts nothing when even that would not make them fit. Answers what is used.
    fn make_room(&mut self, bytes: u64) -> io::Result<u64> {
        let capacity = self.store.capacity;
        let Contents { mut used, entries } = self.walk()?;
        let kept = used - entries.iter().map(|(_, size, _)| size).sum::<u64>();
        if used.saturating_add(bytes) <= capacity || kept.saturating_add(bytes) > capacity {
            return Ok(used);
        }
        let target = capacity / 10 * 9;
        let mut entries = entries;
        entries.sort_unstable();
        let mut evicted = 0_u64;
        for (_, size, path) in entries {
            if used.saturating_add(bytes) <= target {
                break;
            }
            if present(fs::remove_file(&path))?.is_some() {
                evicted += 1;
            }
            used -= size;
            self.store.prune_folders(&path);
        }
        tracing::info!(evicted, used, "evicted compiler cache entries");
        Ok(used)
    }

    /// Reads the whole folder and removes the uploads whose proxy is gone.
    fn walk(&self) -> io::Result<Contents> {
        let root = &self.store.root;
        let mut found = Contents {
            used: 0,
            entries: Vec::new(),
        };
        let mut folders = vec![root.clone()];
        while let Some(folder) = folders.pop() {
            let top = folder == *root;
            let below = folder.parent() == Some(root);
            let staging = below && folder.ends_with(STAGING);
            for item in fs::read_dir(&folder)? {
                let item = item?;
                let path = item.path();
                let name = item.file_name();
                let Some(meta) = present(fs::symlink_metadata(&path))? else {
                    continue;
                };
                if meta.is_dir() {
                    folders.push(path);
                } else if meta.is_file() && !(top && name == OsStr::new(QUOTA)) {
                    let modified = meta.modified()?;
                    let size = charge(meta.len());
                    if staging && self.abandoned(modified) {
                        fs::remove_file(&path)?;
                        continue;
                    }
                    found.used += size;
                    let probe = below && name == OsStr::new(PROBE);
                    if !staging && !probe {
                        found.entries.push((modified, size, path));
                    }
                }
            }
        }
        Ok(found)
    }

    /// Another proxy may still write an upload, but never for longer than its body may take.
    fn abandoned(&self, modified: SystemTime) -> bool {
        SystemTime::now()
            .duration_since(modified)
            .is_ok_and(|age| age > self.store.put_timeout * 2)
    }
}

/// An upload in progress and the space it holds. Dropping it gives the space back.
#[derive(Debug)]
struct Upload {
    store: Arc<Store>,
    path: PathBuf,
    file: File,
    /// The length of the file, which is what the upload reserved.
    reserved: u64,
    published: bool,
}

impl Upload {
    /// Reserves `bytes` and makes the upload's file. `None` when they do not fit.
    fn begin(store: &Arc<Store>, bytes: u64) -> io::Result<Option<(Self, File)>> {
        let mut quota = store.lock()?;
        if !quota.reserve(charge(bytes))? {
            return Ok(None);
        }
        let (path, file) = loop {
            let sequence = store.sequence.fetch_add(1, Ordering::Relaxed);
            let path = store
                .root
                .join(STAGING)
                .join(format!("{}-{sequence}.tmp", std::process::id()));
            let made = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path);
            match made {
                Ok(file) => break (path, file),
                // Left behind by an earlier process with this ID.
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => {
                    let used = quota.used()?;
                    quota.set(used.saturating_sub(charge(bytes)))?;
                    return Err(error);
                }
            }
        };
        // Under the same lock as the count: a walk in between would find less than what is counted.
        let sized = file.set_len(bytes);
        drop(quota);
        let upload = Self {
            store: Arc::clone(store),
            path,
            file,
            reserved: bytes,
            published: false,
        };
        sized?;
        let writer = upload.file.try_clone()?;
        Ok(Some((upload, writer)))
    }

    /// Reserves up to `bytes` in all. Answers false when they do not fit.
    fn grow(&mut self, bytes: u64) -> io::Result<bool> {
        let mut quota = self.store.lock()?;
        let more = charge(bytes).saturating_sub(charge(self.reserved));
        if !quota.reserve(more)? {
            return Ok(false);
        }
        self.reserved = bytes;
        self.file.set_len(bytes)?;
        Ok(true)
    }

    /// Publishes the first `written` bytes as `key`. `None` when a folder or another entry is in the way.
    fn commit(mut self, key: &Key, written: u64) -> io::Result<Option<StatusCode>> {
        let store = Arc::clone(&self.store);
        let mut quota = store.lock()?;
        let target = key.path(&store.root);
        let replaced = match present(fs::symlink_metadata(&target))? {
            None => None,
            Some(meta) if meta.is_file() => Some(charge(meta.len())),
            Some(_) => return Ok(None),
        };
        self.file.set_len(written)?;
        let used = quota
            .used()?
            .saturating_sub(charge(self.reserved))
            .saturating_add(charge(written));
        // From here on it holds only what it wrote, also when it is not published after all.
        quota.set(used)?;
        self.reserved = written;
        let mut retried = false;
        loop {
            for folder in key.folders(&store.root) {
                match present(fs::symlink_metadata(&folder))? {
                    None => match DirBuilder::new().mode(0o700).create(&folder) {
                        Err(error) if error.kind() == ErrorKind::NotADirectory => return Ok(None),
                        made => made?,
                    },
                    Some(meta) if meta.is_dir() => {}
                    Some(_) => return Ok(None),
                }
            }
            match fs::rename(&self.path, &target) {
                Err(error) if error.kind() == ErrorKind::NotFound && !retried => retried = true,
                renamed => break renamed?,
            }
        }
        self.published = true;
        quota.set(used.saturating_sub(replaced.unwrap_or(0)))?;
        Ok(Some(if replaced.is_some() {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::CREATED
        }))
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        let store = Arc::clone(&self.store);
        let path = std::mem::take(&mut self.path);
        let reserved = charge(self.reserved);
        let release = move || {
            let released = store.lock().and_then(|mut quota| {
                let used = quota.used()?;
                // A walk may have removed it first, and then counted without it.
                if present(fs::remove_file(&path))?.is_some() {
                    quota.set(used.saturating_sub(reserved))?;
                }
                Ok(())
            });
            if let Err(error) = released {
                tracing::warn!(%error, "release a compiler cache upload");
            }
        };
        // The lock can block, and a client that goes away drops its upload on the connection's own thread.
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(release)),
            Err(_) => release(),
        }
    }
}

#[cfg(test)]
#[path = "sccache_tests.rs"]
mod tests;
