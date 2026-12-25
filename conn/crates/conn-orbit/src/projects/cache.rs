//! A durable cache of confirmed Project identity: the last `project:sync` snapshot a confirmed
//! Hub and account received, kept on disk so a cold start can show Project names, icons and
//! filings before the first live read answers.
//!
//! # Scope
//!
//! Every entry belongs to one `(hub_identity, account_identity)` pair, a [`CacheScope`]. The
//! host confirms both before anything is read or written: `hub_identity` names the Hub it
//! reached, and `account_identity` is the subject of the held session that Hub confirmed. Until
//! both are confirmed the cache refuses every read and write ([`ProjectCacheError::Unconfirmed`]).
//! Project ids are numbers each Hub assigns on its own, so Project `7` of one Hub or account says
//! nothing about Project `7` of another: each scope has its own file, and a file whose recorded
//! scope differs from the one asked for is never shown.
//!
//! Any change of either identity, a sign-out, or a new cache directory starts a new epoch. A
//! [`CacheTicket`] taken before a read names its epoch, so an answer that arrives after the
//! switch is refused ([`ProjectCacheError::Stale`]) instead of landing in the new scope.
//!
//! # What the cache is not
//!
//! It holds display data only: Project ids, slugs, names, icons and thread filings. It holds no
//! token, URL or session, so it can never authorize a request, stand in for the Hub's
//! confirmation or restore a session. A cached snapshot is shown only once the host has already
//! confirmed the scope, and the next live read replaces it whole.
//!
//! # File format
//!
//! One JSON file per scope in the host's cache directory, named after a hash of the scope and
//! holding `schema_version`, the scope itself and the snapshot. Writes go to a temporary file in
//! the same directory, are flushed, then renamed over the old file, so a reader sees the old file
//! or the new one and never a torn write. A file that does not parse, carries another
//! `schema_version`, or fails the same validation as a live snapshot is deleted and read as empty.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};

use super::{
    OrbitProjectIcon, OrbitProjectSync, ProjectIconWriteError, ProjectIconWritten,
    ProjectSyncChanges, ProjectSyncSnapshot, reconcile_project_sync, validate_project_sync,
};
use crate::gateway::GatewayTransport;
use crate::profile::ProfileError;

/// The on-disk format's version. Bump it with any change a previous build could misread; a file
/// with any other version is discarded.
pub const PROJECT_CACHE_SCHEMA_VERSION: u32 = 1;

const FILE_PREFIX: &str = "orbit-project-identity-";
const FILE_SUFFIX: &str = ".json";

/// The confirmed Hub and account a cache entry belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CacheScope {
    /// The Hub the host reached and confirmed.
    pub hub_identity: String,
    /// The subject of the held session that Hub confirmed.
    pub account_identity: String,
}

impl CacheScope {
    fn file_name(&self) -> String {
        // FNV-1a over both lengths and values, so ("ab", "c") and ("a", "bc") differ. A collision
        // is harmless: the file records its scope, and a mismatch reads as empty.
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let mut feed = |bytes: &[u8]| {
            for &b in bytes {
                hash ^= u64::from(b);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        for part in [&self.hub_identity, &self.account_identity] {
            feed(&(part.len() as u64).to_le_bytes());
            feed(part.as_bytes());
        }
        format!("{FILE_PREFIX}{hash:016x}{FILE_SUFFIX}")
    }

    /// The scope a build from before the Hub's name changed kept this one under
    /// ([`crate::hub_identity::current_scope`]).
    fn legacy(&self) -> Option<Self> {
        Some(Self {
            hub_identity: crate::hub_identity::legacy_scope(&self.hub_identity)?,
            account_identity: self.account_identity.clone(),
        })
    }
}

/// Why the cache refused a read or write.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProjectCacheError {
    /// The Hub or the account is not confirmed yet.
    #[error("the Hub and account must both be confirmed before the Project cache is used")]
    Unconfirmed,
    /// The answer was read for an identity that has since been replaced or signed out.
    #[error("the Project cache identity changed while this answer was read")]
    Stale,
    /// The snapshot could not be written. The in-memory entry still holds it.
    #[error("the Project cache could not be written: {0}")]
    Io(String),
}

/// Taken before a read; [`ProjectIdentityCache::record`] accepts the answer only while the epoch
/// it names is still current.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheTicket {
    epoch: u64,
    scope: CacheScope,
}

impl CacheTicket {
    /// The scope this ticket was taken under.
    #[must_use]
    pub fn scope(&self) -> &CacheScope {
        &self.scope
    }
}

/// Where the active entry came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachedOrigin {
    /// Read back from disk on hydrate: shown until a live read replaces it.
    Disk,
    /// Recorded from a live read in this session.
    Live,
}

/// The confirmed Project identity of one scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedProjectIdentity {
    pub scope: CacheScope,
    pub snapshot: Arc<ProjectSyncSnapshot>,
    pub origin: CachedOrigin,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CacheFile {
    schema_version: u32,
    scope: CacheScope,
    snapshot: ProjectSyncSnapshot,
}

/// Only the version, so a file from a newer build is recognized before its body is parsed.
#[derive(Deserialize)]
struct CacheFileVersion {
    schema_version: u32,
}

/// The confirmed Project identity cache. Not thread-safe by itself; [`CachedProjectSync`] holds
/// one behind a lock.
#[derive(Debug)]
pub struct ProjectIdentityCache {
    dir: Option<PathBuf>,
    hub: Option<String>,
    account: Option<String>,
    epoch: u64,
    active: Option<Arc<CachedProjectIdentity>>,
}

impl ProjectIdentityCache {
    /// A cache that persists in `dir`, the host's application-support directory for it. The
    /// directory is created on the first write.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: Some(dir.into()),
            ..Self::memory_only()
        }
    }

    /// A cache that keeps the active entry in memory and persists nothing, until the host injects
    /// a directory with [`Self::set_directory`].
    #[must_use]
    pub fn memory_only() -> Self {
        Self {
            dir: None,
            hub: None,
            account: None,
            epoch: 0,
            active: None,
        }
    }

    /// The directory the cache persists in, if any.
    #[must_use]
    pub fn directory(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// Persists in `dir` from now on. A different directory starts a new epoch: the active entry
    /// goes and answers in flight are refused.
    pub fn set_directory(&mut self, dir: impl Into<PathBuf>) {
        let dir = dir.into();
        if self.dir.as_ref() != Some(&dir) {
            self.dir = Some(dir);
            self.switch();
        }
    }

    /// Confirms the Hub. A different Hub than before starts a new epoch.
    pub fn confirm_hub(&mut self, hub_identity: &str) {
        let hub = non_empty(hub_identity);
        if self.hub != hub {
            self.hub = hub;
            self.switch();
        }
    }

    /// Confirms the account: the held-session subject the Hub confirmed. A different account
    /// than before starts a new epoch.
    pub fn confirm_account(&mut self, account_identity: &str) {
        let account = non_empty(account_identity);
        if self.account != account {
            self.account = account;
            self.switch();
        }
    }

    /// Signs out: the account is no longer confirmed, the active entry goes and answers in flight
    /// are refused. The file stays for the next time this account is confirmed; it holds display
    /// data only.
    pub fn sign_out(&mut self) {
        self.account = None;
        self.switch();
    }

    /// Forgets the Hub and the account, as when the host disconnects from the Hub.
    pub fn reset(&mut self) {
        self.hub = None;
        self.account = None;
        self.switch();
    }

    fn switch(&mut self) {
        self.epoch += 1;
        self.active = None;
    }

    /// The confirmed scope, when both identities are confirmed.
    #[must_use]
    pub fn scope(&self) -> Option<CacheScope> {
        Some(CacheScope {
            hub_identity: self.hub.clone()?,
            account_identity: self.account.clone()?,
        })
    }

    /// The current epoch; it moves on with every identity switch.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// A ticket for a read started now.
    ///
    /// # Errors
    /// [`ProjectCacheError::Unconfirmed`] until both identities are confirmed.
    pub fn ticket(&self) -> Result<CacheTicket, ProjectCacheError> {
        let scope = self.scope().ok_or(ProjectCacheError::Unconfirmed)?;
        Ok(CacheTicket {
            epoch: self.epoch,
            scope,
        })
    }

    /// Whether `ticket` still names the current epoch.
    #[must_use]
    pub fn is_current(&self, ticket: &CacheTicket) -> bool {
        ticket.epoch == self.epoch
    }

    /// The active entry, if one was hydrated or recorded in this epoch.
    #[must_use]
    pub fn active(&self) -> Option<Arc<CachedProjectIdentity>> {
        self.active.clone()
    }

    /// The confirmed scope's entry: the active one, else the one on disk. A missing, corrupt,
    /// other-version or other-scope file reads as `None`; a corrupt or other-version file is
    /// deleted. A file kept under the Hub's older name is read until a live read replaces it.
    ///
    /// # Errors
    /// [`ProjectCacheError::Unconfirmed`] until both identities are confirmed.
    pub fn hydrate(&mut self) -> Result<Option<Arc<CachedProjectIdentity>>, ProjectCacheError> {
        let scope = self.scope().ok_or(ProjectCacheError::Unconfirmed)?;
        if let Some(active) = &self.active {
            return Ok(Some(Arc::clone(active)));
        }
        let Some(dir) = &self.dir else {
            return Ok(None);
        };
        let read = |scope: &CacheScope| read_file(&dir.join(scope.file_name()), scope);
        let Some(snapshot) = read(&scope).or_else(|| read(&scope.legacy()?)) else {
            return Ok(None);
        };
        let entry = Arc::new(CachedProjectIdentity {
            scope,
            snapshot: Arc::new(snapshot),
            origin: CachedOrigin::Disk,
        });
        self.active = Some(Arc::clone(&entry));
        Ok(Some(entry))
    }

    /// Records a validated live snapshot read under `ticket`: it becomes the active entry and
    /// replaces the scope's file whole, so removed Projects, unfilings, reassignments and cleared
    /// icons are kept exactly as the Hub reported them.
    ///
    /// # Errors
    /// [`ProjectCacheError::Stale`] when the identity changed since `ticket` was taken (nothing is
    /// recorded), or [`ProjectCacheError::Io`] when the file could not be written (the active
    /// entry still holds the snapshot).
    pub fn record(
        &mut self,
        ticket: &CacheTicket,
        snapshot: Arc<ProjectSyncSnapshot>,
    ) -> Result<Arc<CachedProjectIdentity>, ProjectCacheError> {
        if !self.is_current(ticket) {
            return Err(ProjectCacheError::Stale);
        }
        let entry = Arc::new(CachedProjectIdentity {
            scope: ticket.scope.clone(),
            snapshot,
            origin: CachedOrigin::Live,
        });
        self.active = Some(Arc::clone(&entry));
        if let Some(dir) = &self.dir {
            write_file(dir, &entry.scope, &entry.snapshot)
                .and_then(|()| remove_legacy(dir, &entry.scope))
                .map_err(|e| ProjectCacheError::Io(e.to_string()))?;
        }
        Ok(entry)
    }

    /// The Hub refused the account under `ticket` (access lost): the scope's entry goes from
    /// memory and disk, so nothing the account can no longer reach is shown again.
    ///
    /// # Errors
    /// [`ProjectCacheError::Stale`] when the identity changed since `ticket` was taken: the new
    /// scope's entry stays.
    pub fn revoke(&mut self, ticket: &CacheTicket) -> Result<(), ProjectCacheError> {
        if !self.is_current(ticket) {
            return Err(ProjectCacheError::Stale);
        }
        self.active = None;
        if let Some(dir) = &self.dir {
            remove_if_present(&dir.join(ticket.scope.file_name()))
                .and_then(|()| remove_legacy(dir, &ticket.scope))
                .map_err(|e| ProjectCacheError::Io(e.to_string()))?;
        }
        Ok(())
    }
}

fn non_empty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn read_file(path: &Path, scope: &CacheScope) -> Option<ProjectSyncSnapshot> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => return None,
    };
    let discard = || {
        let _ = remove_if_present(path);
        None
    };
    match serde_json::from_slice::<CacheFileVersion>(&bytes) {
        Ok(v) if v.schema_version == PROJECT_CACHE_SCHEMA_VERSION => {}
        _ => return discard(),
    }
    let Ok(file) = serde_json::from_slice::<CacheFile>(&bytes) else {
        return discard();
    };
    if validate_project_sync(&file.snapshot).is_err() {
        return discard();
    }
    // Another scope's file under this name (a hash collision): not ours to show or to delete.
    (file.scope == *scope).then_some(file.snapshot)
}

fn write_file(
    dir: &Path,
    scope: &CacheScope,
    snapshot: &ProjectSyncSnapshot,
) -> std::io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    fs::create_dir_all(dir)?;
    let body = serde_json::to_vec(&CacheFile {
        schema_version: PROJECT_CACHE_SCHEMA_VERSION,
        scope: scope.clone(),
        snapshot: snapshot.clone(),
    })
    .map_err(std::io::Error::other)?;
    let name = scope.file_name();
    let tmp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let written = (|| {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&body)?;
        file.sync_all()?;
        fs::rename(&tmp, dir.join(&name))
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// Removes the file `scope` had under the Hub's older name, so no older snapshot outlives a newer one or a revocation.
fn remove_legacy(dir: &Path, scope: &CacheScope) -> std::io::Result<()> {
    scope.legacy().map_or(Ok(()), |legacy| {
        remove_if_present(&dir.join(legacy.file_name()))
    })
}

fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Why a [`CachedProjectSync::sync`] answer was not applied.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CachedSyncError {
    /// The read failed; the last snapshot stays.
    #[error(transparent)]
    Sync(#[from] ProfileError),
    /// The Hub or account changed while the read was in flight; its answer was dropped.
    #[error("the Hub or account changed while Projects were read")]
    Superseded,
}

/// The result of one applied [`CachedProjectSync::sync`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedSyncOutcome {
    pub snapshot: Arc<ProjectSyncSnapshot>,
    /// What changed against the last live snapshot of this scope, else against the entry
    /// hydrated from disk, else against nothing.
    pub changes: ProjectSyncChanges,
    /// The snapshot was written to the cache. `false` while the scope is unconfirmed, without a
    /// directory, or when the write failed.
    pub persisted: bool,
}

/// [`OrbitProjectSync`] that feeds the confirmed identity cache.
///
/// Each confirmed scope gets its own reader, so one scope's snapshot never reconciles against
/// another's. A read takes a [`CacheTicket`] first; when the identity switches before the answer
/// arrives, the answer is dropped ([`CachedSyncError::Superseded`]). A `401` or `403` from the
/// Hub revokes the scope's entry.
#[derive(Clone)]
pub struct CachedProjectSync {
    transport: Arc<dyn GatewayTransport>,
    state: Arc<Mutex<SyncState>>,
}

struct SyncState {
    cache: ProjectIdentityCache,
    /// The reader for `reader_epoch`; rebuilt on the first read of a new epoch.
    reader: OrbitProjectSync,
    reader_epoch: u64,
}

impl std::fmt::Debug for CachedProjectSync {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedProjectSync").finish_non_exhaustive()
    }
}

impl CachedProjectSync {
    /// Reads through `transport` and keeps confirmed answers in `cache`.
    #[must_use]
    pub fn new(transport: Arc<dyn GatewayTransport>, cache: ProjectIdentityCache) -> Self {
        let reader_epoch = cache.epoch();
        Self {
            state: Arc::new(Mutex::new(SyncState {
                cache,
                reader: OrbitProjectSync::new(Arc::clone(&transport)),
                reader_epoch,
            })),
            transport,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SyncState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `f` on the cache, for confirming identities, signing out or hydrating.
    pub fn with_cache<T>(&self, f: impl FnOnce(&mut ProjectIdentityCache) -> T) -> T {
        f(&mut self.lock().cache)
    }

    /// The last live snapshot read in the current epoch.
    #[must_use]
    pub fn last_snapshot(&self) -> Option<Arc<ProjectSyncSnapshot>> {
        let state = self.lock();
        if state.reader_epoch != state.cache.epoch() {
            return None;
        }
        state.reader.last_snapshot()
    }

    /// Reads one snapshot and records it for the confirmed scope.
    ///
    /// Reads still run while the scope is unconfirmed (the answer is then returned but never
    /// written), so cached data never gates a live read.
    ///
    /// # Errors
    /// [`CachedSyncError::Sync`] when the read failed, or [`CachedSyncError::Superseded`] when the
    /// identity changed while it ran.
    pub async fn sync(&self) -> Result<CachedSyncOutcome, CachedSyncError> {
        let (reader, epoch, ticket, baseline) = {
            let mut state = self.lock();
            let epoch = Self::current_reader(&mut state, &self.transport);
            let baseline = match state.reader.last_snapshot() {
                Some(_) => None,
                None => state.cache.active().map(|a| Arc::clone(&a.snapshot)),
            };
            (
                state.reader.clone(),
                epoch,
                state.cache.ticket().ok(),
                baseline,
            )
        };
        let result = reader.sync().await;
        let mut state = self.lock();
        if state.cache.epoch() != epoch {
            return Err(CachedSyncError::Superseded);
        }
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                if let (Some(ticket), ProfileError::Gateway { status, .. }) = (&ticket, &error)
                    && matches!(status, 401 | 403)
                {
                    let _ = state.cache.revoke(ticket);
                }
                return Err(error.into());
            }
        };
        let changes = match &baseline {
            Some(cached) => reconcile_project_sync(Some(cached), &outcome.snapshot),
            None => outcome.changes,
        };
        let persisted = match &ticket {
            Some(ticket) => {
                let recorded = state.cache.record(ticket, Arc::clone(&outcome.snapshot));
                recorded.is_ok() && state.cache.directory().is_some()
            }
            None => false,
        };
        Ok(CachedSyncOutcome {
            snapshot: outcome.snapshot,
            changes,
            persisted,
        })
    }

    /// The current epoch's reader, rebuilt when the identity switched since the last read.
    fn current_reader(state: &mut SyncState, transport: &Arc<dyn GatewayTransport>) -> u64 {
        let epoch = state.cache.epoch();
        if state.reader_epoch != epoch {
            state.reader = OrbitProjectSync::new(Arc::clone(transport));
            state.reader_epoch = epoch;
        }
        epoch
    }

    /// Sets (`Some`) or clears (`None`, sent as `"icon": null`) the icon of Project `slug` with a
    /// compare-and-set on `expected_icon_revision`, in turn with this scope's syncs
    /// ([`OrbitProjectSync::write_project_icon`]).
    ///
    /// The cache is not written: the next [`Self::sync`] reads the Hub's answer and records it.
    /// A `401` or `403` here is the Hub refusing the write, not the scope's read access, so the
    /// cached entry stays.
    ///
    /// # Errors
    /// [`CachedIconWriteError::Write`] with the writer's error (a conflict is never resent), or
    /// [`CachedIconWriteError::Superseded`] when the Hub or account changed (sign-out included)
    /// while the write ran: its answer belongs to the scope before and is dropped.
    pub async fn write_project_icon(
        &self,
        slug: &str,
        icon: Option<&OrbitProjectIcon>,
        expected_icon_revision: Option<i64>,
    ) -> Result<ProjectIconWritten, CachedIconWriteError> {
        let (reader, epoch) = {
            let mut state = self.lock();
            let epoch = Self::current_reader(&mut state, &self.transport);
            (state.reader.clone(), epoch)
        };
        let result = reader
            .write_project_icon(slug, icon, expected_icon_revision)
            .await;
        if self.lock().cache.epoch() != epoch {
            return Err(CachedIconWriteError::Superseded);
        }
        result.map_err(CachedIconWriteError::Write)
    }
}

/// Why a [`CachedProjectSync::write_project_icon`] answer is not the current scope's.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CachedIconWriteError {
    /// The write was refused or failed.
    #[error(transparent)]
    Write(#[from] ProjectIconWriteError),
    /// The Hub or account changed while the write ran; its answer was dropped.
    #[error("the Hub or account changed while the Project icon was written")]
    Superseded,
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use serde_json::{Value, json};

    use super::*;
    use crate::gateway::{BoxFuture, GatewayError, GatewayRequest, GatewayResponse};
    use crate::projects::{OrbitProjectIcon, ProjectIconColor, ThreadFiling, decode_project_sync};

    fn scratch() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    fn body(projects: Value, filings: Value) -> Value {
        json!({"data": {
            "environments": ["env-a"],
            "projects": projects,
            "filings": filings,
            "limits": {"projects": 100, "filings": 100}
        }})
    }

    fn snapshot(projects: Value, filings: Value) -> Arc<ProjectSyncSnapshot> {
        Arc::new(decode_project_sync(&body(projects, filings)).expect("valid"))
    }

    fn acme(icon: Value) -> Value {
        json!({"id": 7, "slug": "acme", "name": "Acme", "icon": icon, "icon_revision": 1})
    }

    fn filing(thread: &str, project: i64) -> Value {
        json!({"environment_id": "env-a", "thread_id": thread, "project_id": project,
               "updated_at": "2026-12-01T00:00:00Z"})
    }

    fn confirmed(dir: &Path, hub: &str, account: &str) -> ProjectIdentityCache {
        let mut cache = ProjectIdentityCache::new(dir);
        cache.confirm_hub(hub);
        cache.confirm_account(account);
        cache
    }

    fn cache_files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .map(|it| {
                it.filter_map(Result::ok)
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    #[test]
    fn refuses_reads_and_writes_until_hub_and_account_are_confirmed() {
        let dir = scratch();
        let mut cache = ProjectIdentityCache::new(dir.path());
        assert_eq!(cache.hydrate(), Err(ProjectCacheError::Unconfirmed));
        assert_eq!(cache.ticket(), Err(ProjectCacheError::Unconfirmed));
        cache.confirm_hub("hub-1");
        assert_eq!(cache.ticket(), Err(ProjectCacheError::Unconfirmed));
        cache.confirm_account("   ");
        assert_eq!(cache.hydrate(), Err(ProjectCacheError::Unconfirmed));
        cache.confirm_account("user-1");
        let ticket = cache.ticket().expect("confirmed");
        assert_eq!(ticket.scope().account_identity, "user-1");
        assert_eq!(cache.hydrate(), Ok(None));
        assert!(cache_files(dir.path()).is_empty());
    }

    #[test]
    fn cold_restart_hydrates_the_confirmed_scope_from_disk() {
        let dir = scratch();
        let snap = snapshot(
            json!([acme(json!({"kind": "emoji", "emoji": "🚀"}))]),
            json!([filing("t1", 7)]),
        );
        {
            let mut cache = confirmed(dir.path(), "hub-1", "user-1");
            let ticket = cache.ticket().expect("ticket");
            let entry = cache.record(&ticket, Arc::clone(&snap)).expect("record");
            assert_eq!(entry.origin, CachedOrigin::Live);
        }
        let files = cache_files(dir.path());
        assert_eq!(files.len(), 1, "one file, no temp left: {files:?}");
        assert!(files[0].starts_with(FILE_PREFIX));

        // A new process: nothing shows before both identities are confirmed again.
        let mut cache = ProjectIdentityCache::new(dir.path());
        cache.confirm_hub("hub-1");
        assert_eq!(cache.hydrate(), Err(ProjectCacheError::Unconfirmed));
        cache.confirm_account("user-1");
        let entry = cache.hydrate().expect("confirmed").expect("cached");
        assert_eq!(entry.origin, CachedOrigin::Disk);
        assert_eq!(entry.snapshot, snap);
        assert_eq!(
            entry.snapshot.filing_of("env-a", "t1"),
            ThreadFiling::Filed(7)
        );
        assert_eq!(
            entry.snapshot.filing_of("env-a", "t2"),
            ThreadFiling::Unfiled
        );
        assert_eq!(
            entry.snapshot.filing_of("env-z", "t1"),
            ThreadFiling::Unknown
        );
    }

    #[test]
    fn colliding_project_ids_stay_apart_across_hubs_and_accounts() {
        let dir = scratch();
        let named = |name: &str| {
            snapshot(
                json!([{"id": 7, "slug": name, "name": name, "icon": null, "icon_revision": 0}]),
                json!([filing("t1", 7)]),
            )
        };
        let scopes = [
            ("hub-1", "user-1", "one-one"),
            ("hub-1", "user-2", "one-two"),
            ("hub-2", "user-1", "two-one"),
        ];
        for (hub, account, name) in scopes {
            let mut cache = confirmed(dir.path(), hub, account);
            let ticket = cache.ticket().expect("ticket");
            cache.record(&ticket, named(name)).expect("record");
        }
        assert_eq!(cache_files(dir.path()).len(), 3);
        let mut seen = 0;
        for (hub, account, name) in scopes {
            let mut cache = confirmed(dir.path(), hub, account);
            let entry = cache.hydrate().expect("ok").expect("cached");
            assert_eq!(
                entry.snapshot.project(7).map(|p| p.slug.as_str()),
                Some(name)
            );
            assert_eq!(entry.scope.hub_identity, hub);
            seen += 1;
        }
        assert_eq!(seen, 3);
        // Length-prefixed hashing: shifting a character between the two halves is another scope.
        let mut cache = confirmed(dir.path(), "hub-1u", "ser-1");
        assert_eq!(cache.hydrate(), Ok(None));
    }

    #[test]
    fn a_file_kept_under_the_hubs_older_name_is_shown_then_replaced_or_revoked() {
        const OLD: &str = "https://gateway.orbit#fleet-ca=ab";
        const NEW: &str = "https://hub.orbit#fleet-ca=ab";
        let snap = snapshot(json!([acme(Value::Null)]), json!([filing("t1", 7)]));
        let stored = || {
            let dir = scratch();
            let mut older = confirmed(dir.path(), OLD, "nick");
            let ticket = older.ticket().expect("ticket");
            older.record(&ticket, Arc::clone(&snap)).expect("record");
            dir
        };

        let dir = stored();
        let mut cache = confirmed(dir.path(), NEW, "nick");
        let entry = cache
            .hydrate()
            .expect("ok")
            .expect("kept under the older name");
        assert_eq!(entry.snapshot, snap);
        assert_eq!(entry.scope.hub_identity, NEW);
        let ticket = cache.ticket().expect("ticket");
        cache.record(&ticket, Arc::clone(&snap)).expect("record");
        assert_eq!(cache_files(dir.path()), [ticket.scope().file_name()]);

        let dir = stored();
        let mut cache = confirmed(dir.path(), NEW, "nick");
        let ticket = cache.ticket().expect("ticket");
        cache.revoke(&ticket).expect("revoke");
        assert!(cache_files(dir.path()).is_empty());

        // Another Fleet Root behind the same name is another Hub.
        let dir = stored();
        let mut cache = confirmed(dir.path(), "https://hub.orbit#fleet-ca=cd", "nick");
        assert_eq!(cache.hydrate(), Ok(None));
    }

    #[test]
    fn a_file_recording_another_scope_is_never_shown() {
        let dir = scratch();
        let mut cache = confirmed(dir.path(), "hub-1", "user-1");
        let ticket = cache.ticket().expect("ticket");
        cache
            .record(&ticket, snapshot(json!([acme(Value::Null)]), json!([])))
            .expect("record");
        let own = dir.path().join(ticket.scope().file_name());
        let other = CacheScope {
            hub_identity: "hub-2".to_owned(),
            account_identity: "user-9".to_owned(),
        };
        // Pretend hub-2/user-9 hashes to hub-1/user-1's name.
        fs::copy(&own, dir.path().join(other.file_name())).expect("copy");
        let mut cache = confirmed(dir.path(), "hub-2", "user-9");
        assert_eq!(cache.hydrate(), Ok(None));
        assert!(dir.path().join(other.file_name()).exists(), "not deleted");
    }

    #[test]
    fn identity_switches_refuse_answers_from_before_and_clear_the_active_entry() {
        let dir = scratch();
        let mut cache = confirmed(dir.path(), "hub-1", "user-1");
        let before = cache.ticket().expect("ticket");
        cache
            .record(&before, snapshot(json!([acme(Value::Null)]), json!([])))
            .expect("record");
        assert!(cache.active().is_some());

        cache.confirm_account("user-2");
        assert!(cache.active().is_none(), "account switch clears");
        let late = snapshot(json!([acme(Value::Null)]), json!([filing("t1", 7)]));
        assert_eq!(
            cache.record(&before, Arc::clone(&late)),
            Err(ProjectCacheError::Stale)
        );
        assert_eq!(cache.revoke(&before), Err(ProjectCacheError::Stale));
        assert_eq!(cache.hydrate(), Ok(None), "user-2 has nothing cached");

        // Re-confirming the same identity is not a switch.
        let current = cache.ticket().expect("ticket");
        cache.confirm_account("user-2");
        cache.confirm_hub("hub-1");
        assert!(cache.is_current(&current));

        cache.sign_out();
        assert!(cache.active().is_none());
        assert_eq!(cache.hydrate(), Err(ProjectCacheError::Unconfirmed));
        assert_eq!(
            cache.record(&current, late),
            Err(ProjectCacheError::Stale),
            "an answer from before sign-out"
        );

        cache.confirm_account("user-1");
        cache.confirm_hub("hub-2");
        assert_eq!(cache.hydrate(), Ok(None), "hub switch");
        cache.confirm_hub("hub-1");
        let entry = cache.hydrate().expect("ok").expect("user-1 on hub-1 again");
        assert!(
            entry.snapshot.filings.is_empty(),
            "the late answer never landed"
        );

        cache.reset();
        assert_eq!(cache.ticket(), Err(ProjectCacheError::Unconfirmed));
    }

    #[test]
    fn corrupt_old_or_newer_files_are_discarded_and_read_as_empty() {
        let dir = scratch();
        let scope = CacheScope {
            hub_identity: "hub-1".to_owned(),
            account_identity: "user-1".to_owned(),
        };
        let path = dir.path().join(scope.file_name());
        let valid = |version: u32| {
            json!({
                "schema_version": version,
                "scope": scope,
                "snapshot": body(json!([acme(Value::Null)]), json!([]))["data"],
            })
            .to_string()
        };
        let cases = [
            "".to_owned(),
            "{not json".to_owned(),
            "[]".to_owned(),
            json!({"schema_version": 1}).to_string(),
            valid(0),
            valid(PROJECT_CACHE_SCHEMA_VERSION + 1),
            // Valid JSON that a live read would refuse: a filing naming an unknown Project.
            json!({
                "schema_version": PROJECT_CACHE_SCHEMA_VERSION,
                "scope": scope,
                "snapshot": body(json!([acme(Value::Null)]), json!([filing("t1", 99)]))["data"],
            })
            .to_string(),
            // A cached session field is not part of the format.
            json!({
                "schema_version": PROJECT_CACHE_SCHEMA_VERSION,
                "scope": scope,
                "snapshot": body(json!([acme(Value::Null)]), json!([]))["data"],
                "access_token": "secret",
            })
            .to_string(),
        ];
        let mut discarded = 0;
        for raw in &cases {
            fs::write(&path, raw).expect("write");
            let mut cache = confirmed(dir.path(), "hub-1", "user-1");
            assert_eq!(cache.hydrate(), Ok(None), "{raw}");
            assert!(!path.exists(), "discarded: {raw}");
            discarded += 1;
        }
        assert_eq!(discarded, cases.len());

        fs::write(&path, valid(PROJECT_CACHE_SCHEMA_VERSION)).expect("write");
        let mut cache = confirmed(dir.path(), "hub-1", "user-1");
        assert!(cache.hydrate().expect("ok").is_some());

        // A corrupt file never blocks the next write.
        fs::write(&path, "garbage").expect("write");
        let mut cache = confirmed(dir.path(), "hub-1", "user-1");
        let ticket = cache.ticket().expect("ticket");
        cache
            .record(&ticket, snapshot(json!([acme(Value::Null)]), json!([])))
            .expect("record over garbage");
        let mut cache = confirmed(dir.path(), "hub-1", "user-1");
        assert!(cache.hydrate().expect("ok").is_some());
    }

    #[test]
    fn the_file_holds_display_data_and_no_session() {
        let dir = scratch();
        let mut cache = confirmed(dir.path(), "https://hub.orbit/#node-3", "subject-42");
        let ticket = cache.ticket().expect("ticket");
        cache
            .record(
                &ticket,
                snapshot(
                    json!([acme(
                        json!({"kind": "lucide", "name": "rocket", "color": "sky"})
                    )]),
                    json!([filing("t1", 7)]),
                ),
            )
            .expect("record");
        let raw = fs::read_to_string(dir.path().join(ticket.scope().file_name())).expect("read");
        let value: Value = serde_json::from_str(&raw).expect("json");
        let mut keys: Vec<&str> = value
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["schema_version", "scope", "snapshot"]);
        for forbidden in ["token", "bearer", "session", "password", "url\""] {
            assert!(!raw.contains(forbidden), "{forbidden} in {raw}");
        }
    }

    #[test]
    fn changed_and_cleared_icons_removals_and_reassignments_replace_the_file_whole() {
        let dir = scratch();
        let mut cache = confirmed(dir.path(), "hub-1", "user-1");
        let beta =
            json!({"id": 8, "slug": "beta", "name": "Beta", "icon": null, "icon_revision": 0});
        let steps = [
            snapshot(
                json!([acme(json!({"kind": "emoji", "emoji": "🚀"})), beta.clone()]),
                json!([filing("t1", 7), filing("t2", 8)]),
            ),
            // Icon changed, t1 reassigned to 8, t2 unfiled.
            snapshot(
                json!([
                    acme(json!({"kind": "monogram", "text": "AC", "color": "rose"})),
                    beta
                ]),
                json!([filing("t1", 8)]),
            ),
            // Icon cleared, Project 8 removed with its filing.
            snapshot(json!([acme(Value::Null)]), json!([])),
        ];
        for step in &steps {
            let ticket = cache.ticket().expect("ticket");
            cache.record(&ticket, Arc::clone(step)).expect("record");
            let mut cold = confirmed(dir.path(), "hub-1", "user-1");
            assert_eq!(&cold.hydrate().expect("ok").expect("cached").snapshot, step);
        }
        let mut cold = confirmed(dir.path(), "hub-1", "user-1");
        let last = cold.hydrate().expect("ok").expect("cached");
        assert_eq!(last.snapshot.project(7).and_then(|p| p.icon.clone()), None);
        assert!(last.snapshot.project(8).is_none());
        assert_eq!(
            last.snapshot.filing_of("env-a", "t1"),
            ThreadFiling::Unfiled
        );
        assert_eq!(
            steps[1].project(7).and_then(|p| p.icon.clone()),
            Some(OrbitProjectIcon::Monogram {
                text: "AC".to_owned(),
                color: ProjectIconColor::Rose,
            })
        );
    }

    #[test]
    fn a_write_failure_keeps_the_active_entry_and_reports_it() {
        let dir = scratch();
        let blocker = dir.path().join("not-a-dir");
        fs::write(&blocker, "file").expect("write");
        let mut cache = confirmed(&blocker, "hub-1", "user-1");
        let ticket = cache.ticket().expect("ticket");
        let snap = snapshot(json!([acme(Value::Null)]), json!([]));
        assert!(matches!(
            cache.record(&ticket, Arc::clone(&snap)),
            Err(ProjectCacheError::Io(_))
        ));
        assert_eq!(cache.active().map(|a| Arc::clone(&a.snapshot)), Some(snap));
    }

    // ------------------------------------------------------------------
    // CachedProjectSync over a scripted Gateway
    // ------------------------------------------------------------------

    type Reply = Result<GatewayResponse, GatewayError>;

    /// Answers each request with the next scripted reply; `hold` gates a reply until released.
    struct Scripted {
        replies: Mutex<VecDeque<Reply>>,
        gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        /// `(path, body)` of each request, in the order sent.
        sent: Mutex<Vec<(String, Option<String>)>>,
    }

    impl Scripted {
        fn new(replies: Vec<Reply>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies.into()),
                gate: Mutex::new(None),
                sent: Mutex::default(),
            })
        }

        fn sent(&self) -> Vec<(String, Option<String>)> {
            self.sent.lock().expect("sent").clone()
        }

        fn hold(&self) -> tokio::sync::oneshot::Sender<()> {
            let (tx, rx) = tokio::sync::oneshot::channel();
            *self.gate.lock().expect("gate") = Some(rx);
            tx
        }
    }

    impl GatewayTransport for Scripted {
        fn send(
            &self,
            request: GatewayRequest,
        ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
            assert!(
                matches!(request.path.as_str(), "/project-sync" | "/projects/acme"),
                "unexpected path {}",
                request.path
            );
            self.sent
                .lock()
                .expect("sent")
                .push((request.path, request.body));
            let reply = self
                .replies
                .lock()
                .expect("replies")
                .pop_front()
                .expect("a scripted reply");
            let gate = self.gate.lock().expect("gate").take();
            Box::pin(async move {
                if let Some(gate) = gate {
                    let _ = gate.await;
                }
                reply
            })
        }
    }

    fn ok(body: &Value) -> Reply {
        Ok(GatewayResponse {
            status: 200,
            body: body.to_string(),
        })
    }

    fn status(code: u16, error: &str) -> Reply {
        Ok(GatewayResponse {
            status: code,
            body: json!({"error": {"code": error, "message": "no"}}).to_string(),
        })
    }

    #[tokio::test]
    async fn cached_sync_reconciles_a_cold_start_against_the_hydrated_entry() {
        let dir = scratch();
        let first = body(
            json!([acme(Value::Null)]),
            json!([filing("t1", 7), filing("t2", 7)]),
        );
        let sync = CachedProjectSync::new(
            Scripted::new(vec![ok(&first)]),
            confirmed(dir.path(), "hub-1", "user-1"),
        );
        let outcome = sync.sync().await.expect("sync");
        assert!(outcome.persisted);

        // Restart: hydrate, then the first live read reports what changed since the cache.
        let second = body(json!([acme(Value::Null)]), json!([filing("t1", 7)]));
        let sync = CachedProjectSync::new(
            Scripted::new(vec![ok(&second)]),
            confirmed(dir.path(), "hub-1", "user-1"),
        );
        let hydrated = sync
            .with_cache(ProjectIdentityCache::hydrate)
            .expect("ok")
            .expect("cached");
        assert_eq!(hydrated.snapshot.filings.len(), 2);
        assert_eq!(sync.last_snapshot(), None, "cache is not a live read");
        let outcome = sync.sync().await.expect("sync");
        assert_eq!(outcome.changes.unfiled.len(), 1);
        assert!(outcome.changes.filed.is_empty(), "t1 was already cached");
        let active = sync.with_cache(|c| c.active()).expect("active");
        assert_eq!(active.origin, CachedOrigin::Live);
    }

    #[tokio::test]
    async fn cached_sync_drops_a_delayed_answer_after_an_identity_switch() {
        let dir = scratch();
        let old = body(json!([acme(Value::Null)]), json!([filing("t1", 7)]));
        let new = body(
            json!([{"id": 7, "slug": "other", "name": "Other", "icon": null, "icon_revision": 0}]),
            json!([]),
        );
        let transport = Scripted::new(vec![ok(&old), ok(&new)]);
        let release = transport.hold();
        let sync = CachedProjectSync::new(transport, confirmed(dir.path(), "hub-1", "user-1"));

        let delayed = tokio::spawn({
            let sync = sync.clone();
            async move { sync.sync().await }
        });
        tokio::task::yield_now().await;
        sync.with_cache(|c| c.confirm_account("user-2"));
        release.send(()).expect("release");
        assert_eq!(
            delayed.await.expect("join"),
            Err(CachedSyncError::Superseded)
        );
        assert!(sync.with_cache(|c| c.active()).is_none());
        assert_eq!(sync.last_snapshot(), None);

        let fresh = sync.sync().await.expect("new identity's read");
        assert_eq!(
            fresh.changes.added_projects,
            [7],
            "not reconciled against user-1"
        );
        assert_eq!(
            fresh.snapshot.project(7).map(|p| p.slug.as_str()),
            Some("other")
        );

        // user-1's file never received the delayed answer.
        let mut cache = confirmed(dir.path(), "hub-1", "user-1");
        assert_eq!(cache.hydrate(), Ok(None));
    }

    #[tokio::test]
    async fn cached_sync_runs_unconfirmed_without_writing_and_revokes_on_access_loss() {
        let dir = scratch();
        let snap = body(json!([acme(Value::Null)]), json!([]));
        let transport = Scripted::new(vec![
            ok(&snap),
            ok(&snap),
            Err(GatewayError::Timeout),
            status(403, "node_access.required"),
        ]);
        let sync = CachedProjectSync::new(transport, ProjectIdentityCache::new(dir.path()));
        let outcome = sync.sync().await.expect("live read still runs");
        assert!(!outcome.persisted);
        assert!(cache_files(dir.path()).is_empty());

        sync.with_cache(|c| {
            c.confirm_hub("hub-1");
            c.confirm_account("user-1");
        });
        assert!(sync.sync().await.expect("sync").persisted);
        assert_eq!(cache_files(dir.path()).len(), 1);

        // A network failure keeps the entry; losing access removes it.
        assert!(matches!(sync.sync().await, Err(CachedSyncError::Sync(_))));
        assert!(sync.with_cache(|c| c.active()).is_some());
        assert!(matches!(
            sync.sync().await,
            Err(CachedSyncError::Sync(ProfileError::Gateway {
                status: 403,
                ..
            }))
        ));
        assert!(sync.with_cache(|c| c.active()).is_none());
        assert!(cache_files(dir.path()).is_empty());
        let mut cold = confirmed(dir.path(), "hub-1", "user-1");
        assert_eq!(cold.hydrate(), Ok(None));
    }

    fn acme_at(icon: Value, revision: i64) -> Value {
        json!({"id": 7, "slug": "acme", "name": "Acme", "icon": icon, "icon_revision": revision})
    }

    fn written(icon: Value, revision: i64) -> Reply {
        ok(&json!({"data": {"id": 7, "slug": "acme", "icon": icon, "icon_revision": revision}}))
    }

    /// Lets every task spawned so far run until it waits.
    async fn settle() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn cached_icon_write_waits_for_a_sync_in_flight_so_it_cannot_land_after_a_clear() {
        let dir = scratch();
        let rocket = json!({"kind": "lucide", "name": "rocket", "color": "blue"});
        let transport = Scripted::new(vec![
            ok(&body(json!([acme_at(rocket.clone(), 3)]), json!([]))),
            written(Value::Null, 4),
            ok(&body(json!([acme_at(Value::Null, 4)]), json!([]))),
        ]);
        let release = transport.hold();
        let sync = CachedProjectSync::new(
            Arc::clone(&transport) as Arc<dyn GatewayTransport>,
            confirmed(dir.path(), "hub-1", "user-1"),
        );

        // A sync that read the Hub before the clear is still in flight when the clear starts.
        let delayed = tokio::spawn({
            let sync = sync.clone();
            async move { sync.sync().await }
        });
        settle().await;
        let clear = tokio::spawn({
            let sync = sync.clone();
            async move { sync.write_project_icon("acme", None, Some(3)).await }
        });
        settle().await;
        assert_eq!(
            transport.sent().len(),
            1,
            "the clear waits for the sync's turn"
        );

        release.send(()).expect("release");
        let before = delayed.await.expect("join").expect("sync");
        assert_eq!(before.snapshot.project(7).map(|p| p.icon_revision), Some(3));
        let cleared = clear.await.expect("join").expect("clear");
        assert_eq!(
            cleared,
            ProjectIconWritten {
                icon: None,
                icon_revision: 4
            }
        );
        let sent = transport.sent();
        assert_eq!(sent[1].0, "/projects/acme");
        let patch: Value = serde_json::from_str(sent[1].1.as_deref().expect("body")).expect("json");
        assert_eq!(patch, json!({"icon": null, "expected_icon_revision": 3}));

        // Nothing older than the clear can be applied after it: the next read is the Hub's.
        let after = sync.sync().await.expect("sync");
        let acme = after.snapshot.project(7).expect("acme");
        assert_eq!((acme.icon.clone(), acme.icon_revision), (None, 4));
        assert_eq!(after.changes.icons.len(), 1, "the clear is reported once");
        let cached = sync.with_cache(|c| c.active()).expect("recorded");
        assert_eq!(cached.snapshot.project(7).map(|p| p.icon_revision), Some(4));
    }

    #[tokio::test]
    async fn cached_icon_write_answer_after_sign_out_or_switch_is_dropped() {
        let dir = scratch();
        let transport = Scripted::new(vec![
            written(Value::Null, 4),
            written(json!({"kind": "emoji", "emoji": "🚀"}), 5),
        ]);
        let sync = CachedProjectSync::new(
            Arc::clone(&transport) as Arc<dyn GatewayTransport>,
            confirmed(dir.path(), "hub-1", "user-1"),
        );

        let release = transport.hold();
        let write = tokio::spawn({
            let sync = sync.clone();
            async move { sync.write_project_icon("acme", None, Some(3)).await }
        });
        settle().await;
        sync.with_cache(ProjectIdentityCache::sign_out);
        release.send(()).expect("release");
        assert_eq!(
            write.await.expect("join"),
            Err(CachedIconWriteError::Superseded)
        );

        let release = transport.hold();
        let icon = OrbitProjectIcon::Emoji {
            emoji: "🚀".to_owned(),
        };
        sync.with_cache(|c| c.confirm_account("user-1"));
        let write = tokio::spawn({
            let sync = sync.clone();
            async move { sync.write_project_icon("acme", Some(&icon), Some(4)).await }
        });
        settle().await;
        sync.with_cache(|c| c.confirm_account("user-2"));
        release.send(()).expect("release");
        assert_eq!(
            write.await.expect("join"),
            Err(CachedIconWriteError::Superseded)
        );
        assert!(sync.with_cache(|c| c.active()).is_none());
    }

    #[tokio::test]
    async fn cached_icon_write_refusals_keep_the_cached_entry_and_never_resend() {
        let dir = scratch();
        let transport = Scripted::new(vec![
            ok(&body(json!([acme_at(Value::Null, 3)]), json!([]))),
            status(403, "project.forbidden"),
            Ok(GatewayResponse {
                status: 409,
                body:
                    json!({"error": {"code": "project.icon_revision_conflict", "message": "stale",
                    "details": {"icon_revision": 6}}})
                    .to_string(),
            }),
        ]);
        let sync = CachedProjectSync::new(
            Arc::clone(&transport) as Arc<dyn GatewayTransport>,
            confirmed(dir.path(), "hub-1", "user-1"),
        );
        sync.sync().await.expect("sync");

        let denied = sync.write_project_icon("acme", None, Some(3)).await;
        assert!(matches!(
            denied,
            Err(CachedIconWriteError::Write(ProjectIconWriteError::Gateway(
                ProfileError::Gateway { status: 403, .. }
            )))
        ));
        assert!(
            sync.with_cache(|c| c.active()).is_some(),
            "a refused write is not lost read access"
        );

        let conflict = sync.write_project_icon("acme", None, Some(3)).await;
        assert_eq!(
            conflict,
            Err(CachedIconWriteError::Write(
                ProjectIconWriteError::Conflict {
                    current_revision: Some(6)
                }
            ))
        );
        assert_eq!(
            sync.write_project_icon("acme", None, None).await,
            Err(CachedIconWriteError::Write(
                ProjectIconWriteError::MissingRevision
            ))
        );
        assert_eq!(
            transport.sent().len(),
            3,
            "no retry, nothing sent unrevisioned"
        );
    }
}
