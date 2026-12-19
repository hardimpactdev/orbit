//! The confirmed Project identity cache and the shared Project monogram rules, for Swift.
//!
//! The host injects its application-support directory ([`OrbitCore::set_project_cache_directory`])
//! and confirms the Hub and account ([`OrbitCore::confirm_project_cache_identity`]); `conn-orbit`
//! owns the file format. Cached data is display data only: it never authorizes a request,
//! confirms a Hub or restores a session.
//!
//! [`hub_filings_of`] feeds a snapshot, live or cached, into `conn-state`'s [`HubFilings`] index.

use std::path::Path;
use std::sync::Arc;

use conn_orbit::monogram::{self, ProjectIconFace};
use conn_orbit::{
    CachedIconWriteError, CachedOrigin, CachedProjectIdentity, CachedProjectSync, CachedSyncError,
    CachedSyncOutcome, OrbitProjectIcon, ProfileError, ProjectIconColor, ProjectIconWriteError,
    ProjectIconWritten, ProjectIdentityCache, ProjectSyncSnapshot,
};
use conn_state::{HubFilings, HubFilingsOrigin, HubProject, HubProjectIcon, OrbitFiling};

use crate::orbit::{
    FfiOrbitProjectIcon, FfiOrbitProjectIconColor, FfiOrbitProjectIconWriteOutcome,
    FfiOrbitProjectSyncSnapshot, OrbitCore,
};
use crate::types::{FfiError, FfiOrbitErrorReason};

/// Maps a [`conn_orbit::CachedProjectSync`] error across the FFI. An answer dropped for an
/// identity switch reads as unreachable: the caller keeps what it shows.
pub(crate) fn sync_error(error: CachedSyncError) -> FfiError {
    match error {
        CachedSyncError::Sync(error) => error.into(),
        superseded @ CachedSyncError::Superseded => FfiError::Orbit {
            message: superseded.to_string(),
            reason: FfiOrbitErrorReason::Unreachable,
        },
    }
}

/// Maps a [`CachedProjectSync::write_project_icon`] answer across the FFI. A conflict and an
/// answer dropped for an identity switch are outcomes, so a conflict is never an
/// [`FfiError::Rpc`] or [`FfiError::Orbit`]; a refusal before sending is invalid input.
pub(crate) fn icon_write_outcome(
    written: Result<ProjectIconWritten, CachedIconWriteError>,
) -> Result<FfiOrbitProjectIconWriteOutcome, FfiError> {
    match written {
        Ok(written) => Ok(FfiOrbitProjectIconWriteOutcome::Written {
            icon: written.icon.map(Into::into),
            icon_revision: written.icon_revision,
        }),
        Err(CachedIconWriteError::Superseded) => Ok(FfiOrbitProjectIconWriteOutcome::Superseded),
        Err(CachedIconWriteError::Write(error)) => match error {
            ProjectIconWriteError::Conflict { current_revision } => {
                Ok(FfiOrbitProjectIconWriteOutcome::Conflict { current_revision })
            }
            ProjectIconWriteError::Gateway(error) => Err(error.into()),
            refused @ (ProjectIconWriteError::MissingRevision
            | ProjectIconWriteError::InvalidRevision(_)
            | ProjectIconWriteError::InvalidProject) => Err(FfiError::InvalidInput {
                message: refused.to_string(),
            }),
        },
    }
}

/// The confirmed Project identity of one Hub and account, as cached.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiCachedProjectIdentity {
    pub hub_identity: String,
    pub account_identity: String,
    pub snapshot: FfiOrbitProjectSyncSnapshot,
    /// Read back from disk, not yet replaced by a live read in this session.
    pub from_disk: bool,
}

impl From<&CachedProjectIdentity> for FfiCachedProjectIdentity {
    fn from(entry: &CachedProjectIdentity) -> Self {
        Self {
            hub_identity: entry.scope.hub_identity.clone(),
            account_identity: entry.scope.account_identity.clone(),
            snapshot: entry.snapshot.as_ref().into(),
            from_disk: entry.origin == CachedOrigin::Disk,
        }
    }
}

#[uniffi::export]
impl OrbitCore {
    /// Persists the confirmed Project identity cache in `directory`, an absolute path in the
    /// host's application-support folder. A different directory than before drops the active
    /// entry and any answer in flight.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::InvalidInput`] when `directory` is empty or not absolute.
    pub fn set_project_cache_directory(&self, directory: String) -> Result<(), FfiError> {
        let directory = directory.trim();
        if directory.is_empty() || !Path::new(directory).is_absolute() {
            return Err(FfiError::InvalidInput {
                message: "the Project cache directory must be an absolute path".to_owned(),
            });
        }
        self.project_sync
            .with_cache(|cache| cache.set_directory(directory));
        Ok(())
    }

    /// Confirms the Hub (`hub_identity`) and account (`account_identity`, the subject of the held
    /// session that Hub confirmed) the cache serves, and returns that scope's cached identity, if
    /// any. Call it only after the Hub confirmed both; a different Hub or account than before
    /// drops the active entry and any answer in flight.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::InvalidInput`] when either identity is empty.
    pub fn confirm_project_cache_identity(
        &self,
        hub_identity: String,
        account_identity: String,
    ) -> Result<Option<FfiCachedProjectIdentity>, FfiError> {
        if hub_identity.trim().is_empty() || account_identity.trim().is_empty() {
            return Err(FfiError::InvalidInput {
                message: "the Hub and account identities must both be confirmed".to_owned(),
            });
        }
        self.project_sync.with_cache(|cache| {
            cache.confirm_hub(&hub_identity);
            cache.confirm_account(&account_identity);
            let entry = cache.hydrate().map_err(|e| FfiError::InvalidInput {
                message: e.to_string(),
            })?;
            Ok(entry.as_deref().map(Into::into))
        })
    }

    /// Signs the account out of the cache: nothing is read or written until an account is
    /// confirmed again, and answers in flight are dropped. Call it on logout and before
    /// confirming another account.
    pub fn sign_out_project_cache(&self) {
        self.project_sync.with_cache(|cache| cache.sign_out());
    }

    /// Forgets the Hub and the account, as when the host disconnects from the Hub.
    pub fn reset_project_cache(&self) {
        self.project_sync.with_cache(|cache| cache.reset());
    }

    /// The confirmed scope's active cached identity: hydrated from disk or recorded from a live
    /// read. `None` until the Hub and account are confirmed.
    #[must_use]
    pub fn cached_project_identity(&self) -> Option<FfiCachedProjectIdentity> {
        self.project_sync
            .with_cache(|cache| cache.active())
            .as_deref()
            .map(Into::into)
    }
}

/// Indexes a `project-sync` snapshot for the sidebar, as `origin` says it was read: by
/// `(environment, thread)` and by Project. A cached index resolves exactly like a live one, so a
/// cached `Unfiled` still blocks Station's metadata.
#[must_use]
pub fn hub_filings_of(snapshot: &ProjectSyncSnapshot, origin: HubFilingsOrigin) -> HubFilings {
    let environments = snapshot.environments.iter().cloned();
    let projects = snapshot.projects.iter().map(|project| HubProject {
        id: project.id,
        slug: project.slug.clone(),
        name: project.name.clone(),
        icon: project.icon.as_ref().map(hub_icon_of),
        icon_revision: Some(project.icon_revision),
    });
    let filings = snapshot
        .filings
        .iter()
        .map(|f| (f.environment_id.clone(), f.thread_id.clone(), f.project_id));
    match origin {
        HubFilingsOrigin::Live => HubFilings::new(environments, projects, filings),
        HubFilingsOrigin::Cached => HubFilings::cached(environments, projects, filings),
    }
}

/// [`hub_filings_of`] for a cached entry.
#[must_use]
pub fn hub_filings_of_cached(entry: &CachedProjectIdentity) -> HubFilings {
    hub_filings_of(&entry.snapshot, HubFilingsOrigin::Cached)
}

// ---------------------------------------------------------------------------
// The session's projection of Hub Project identity into its shell
// ---------------------------------------------------------------------------

/// The Hub and account a live, verified `GET /conn/me` answer confirmed: the scope of the
/// Project identity cache.
///
/// `hub` is the identity of the Hub that answered (the Gateway origin and its Fleet Root CA's key
/// identifier, read from the TLS chain the platform verifier accepted), with the Orbit Node id
/// the answer carries. `account` is the Node the answer named. Neither is ever a Project id, a
/// Project's display name or anything read back from a saved session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConfirmedScope {
    hub: String,
    account: String,
}

impl ConfirmedScope {
    /// The scope an answer naming Node `node_id` / `node_name` confirmed on Hub `hub`. `None`
    /// when either identity is blank: nothing is confirmed then.
    pub(crate) fn of(hub: &str, node_id: i64, node_name: &str) -> Option<Self> {
        let (hub, account) = (hub.trim(), node_name.trim());
        if hub.is_empty() || account.is_empty() {
            return None;
        }
        let hub = match node_id {
            0 => hub.to_owned(),
            id => format!("{hub}#node={id}"),
        };
        Some(Self {
            hub,
            account: account.to_owned(),
        })
    }
}

/// What a projection step did to the Hub identity the shell shows.
#[derive(Clone, Debug)]
pub(crate) enum Projected {
    /// Nothing the shell shows changed.
    Kept,
    /// Show this index: a live snapshot, or the confirmed scope's cached one.
    Shown(Arc<HubFilings>),
    /// The shown identity was withdrawn (access lost, account switched, Hub replaced or signed
    /// out): show none.
    Cleared,
}

/// Where the Hub identity a session shows came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum FfiProjectIdentityOrigin {
    /// A live `project-sync` read in this session.
    Live,
    /// The confirmed scope's Project identity cache, until a live read replaces it.
    Cached,
}

/// The Hub Project identity a session projects into its thread list.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiProjectIdentityStatus {
    /// A live Hub answer confirmed the Hub and account the cache serves.
    pub confirmed: bool,
    /// Where the shown identity came from; `None` when none is shown (threads then fall back to
    /// Station's filings).
    pub shown: Option<FfiProjectIdentityOrigin>,
}

/// The Hub Project identity one session shows, and the confirmed scope it was read for.
///
/// Every step that withdraws what is shown moves `generation` on, so a read started before it
/// can never land afterwards. Mirrors Desktop's `HubProjectSync`.
#[derive(Debug, Default)]
pub(crate) struct HubProjection {
    confirmed: Option<ConfirmedScope>,
    generation: u64,
    filings: Option<Arc<HubFilings>>,
}

impl HubProjection {
    /// The generation a read must still match when it applies.
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// The index the shell resolves threads with.
    pub(crate) fn filings(&self) -> Option<Arc<HubFilings>> {
        self.filings.clone()
    }

    pub(crate) fn status(&self) -> FfiProjectIdentityStatus {
        FfiProjectIdentityStatus {
            confirmed: self.confirmed.is_some(),
            shown: self.filings.as_ref().map(|f| {
                if f.is_cached() {
                    FfiProjectIdentityOrigin::Cached
                } else {
                    FfiProjectIdentityOrigin::Live
                }
            }),
        }
    }

    /// The Projects whose icon may be edited: those of a live read shown for a confirmed Hub and
    /// account, each with the `icon_revision` that read confirmed. Empty while nothing live is
    /// shown or no account is confirmed, so an edit never names a cached or guessed revision.
    pub(crate) fn editable_projects(&self) -> Vec<crate::orbit::FfiOrbitSyncProject> {
        let Some(filings) = self.filings.as_ref().filter(|f| !f.is_cached()) else {
            return Vec::new();
        };
        if self.confirmed.is_none() {
            return Vec::new();
        }
        filings
            .projects()
            .filter_map(|project| {
                Some(crate::orbit::FfiOrbitSyncProject {
                    id: project.id,
                    slug: project.slug.clone(),
                    name: project.name.clone(),
                    icon: project.icon.as_ref().map(|icon| orbit_icon_of(icon).into()),
                    icon_revision: project.icon_revision?,
                })
            })
            .collect()
    }

    fn withdraw(&mut self) -> Projected {
        self.generation += 1;
        match self.filings.take() {
            Some(_) => Projected::Cleared,
            None => Projected::Kept,
        }
    }

    /// A live Hub answer confirmed `who`. Another account or Hub than before clears what is
    /// shown at once (a replaced Hub's file is revoked: its Project ids name nothing on the new
    /// one). With nothing shown, the confirmed scope's cached identity is shown until a live read
    /// replaces it.
    pub(crate) fn confirm(&mut self, sync: &CachedProjectSync, who: &ConfirmedScope) -> Projected {
        let switched = self.confirmed.as_ref().is_some_and(|before| before != who);
        self.confirmed = Some(who.clone());
        let withdrawn = if switched {
            self.withdraw()
        } else {
            Projected::Kept
        };
        let cached = sync.with_cache(|cache| {
            if let Ok(ticket) = cache.ticket()
                && ticket.scope().hub_identity != who.hub
            {
                let _ = cache.revoke(&ticket);
            }
            cache.confirm_hub(&who.hub);
            cache.confirm_account(&who.account);
            cache.hydrate().ok().flatten()
        });
        match cached {
            Some(entry) if self.filings.is_none() => {
                let origin = match entry.origin {
                    CachedOrigin::Disk => HubFilingsOrigin::Cached,
                    CachedOrigin::Live => HubFilingsOrigin::Live,
                };
                let filings = Arc::new(hub_filings_of(&entry.snapshot, origin));
                self.filings = Some(Arc::clone(&filings));
                Projected::Shown(filings)
            }
            _ => withdrawn,
        }
    }

    /// Signed out, or the Hub refused the account: nothing is read from or written to the cache
    /// until an account is confirmed again, reads in flight are dropped and nothing stays shown.
    pub(crate) fn sign_out(&mut self, sync: &CachedProjectSync) -> Projected {
        sync.with_cache(ProjectIdentityCache::sign_out);
        self.confirmed = None;
        self.withdraw()
    }

    /// The host left the Hub (disconnected or replaced it): the cache forgets both identities.
    pub(crate) fn reset(&mut self, sync: &CachedProjectSync) -> Projected {
        sync.with_cache(ProjectIdentityCache::reset);
        self.confirmed = None;
        self.withdraw()
    }

    /// Applies a finished read started at `generation`. A live snapshot replaces what is shown,
    /// cached or live. A transient failure, an answer superseded by an identity switch or by a
    /// newer read, or one started before a withdrawal keeps it. A `401`/`403` clears it (the
    /// cache has already revoked the scope's entry).
    pub(crate) fn apply(
        &mut self,
        generation: u64,
        sync: &CachedProjectSync,
        read: &Result<CachedSyncOutcome, CachedSyncError>,
    ) -> Projected {
        if generation != self.generation {
            return Projected::Kept;
        }
        let outcome = match read {
            Ok(outcome) => outcome,
            Err(CachedSyncError::Sync(error)) if access_withdrawn(error) => {
                return self.withdraw();
            }
            Err(_) => return Projected::Kept,
        };
        // Reads apply one at a time in the reader; a read that finished there before a newer
        // one but reached here after it is not the last snapshot any more.
        let latest = sync
            .last_snapshot()
            .is_some_and(|last| Arc::ptr_eq(&last, &outcome.snapshot));
        if !latest {
            return Projected::Kept;
        }
        let live_shown = self.filings.as_ref().is_some_and(|f| !f.is_cached());
        if live_shown && outcome.changes.is_empty() {
            return Projected::Kept;
        }
        let filings = Arc::new(hub_filings_of(&outcome.snapshot, HubFilingsOrigin::Live));
        self.filings = Some(Arc::clone(&filings));
        Projected::Shown(filings)
    }
}

/// Whether `error` is the Hub refusing this caller (`401`/`403`), not a transient failure.
pub(crate) fn access_withdrawn(error: &ProfileError) -> bool {
    matches!(
        error,
        ProfileError::Gateway {
            status: 401 | 403,
            ..
        }
    )
}

/// The icon slot of a thread's Orbit Project filing, by the shared fallback rules: the Hub
/// Project's own icon, else its label's monogram. A Station filing knows only its slug.
pub(crate) fn filing_face(filing: &OrbitFiling<'_>) -> Option<FfiOrbitProjectIconFace> {
    match filing {
        OrbitFiling::Hub(project) => {
            let icon = project.icon.as_ref().map(orbit_icon_of);
            Some(monogram::project_icon_face(&project.name, &project.slug, icon.as_ref()).into())
        }
        OrbitFiling::Station(project) => {
            Some(monogram::project_icon_face("", &project.slug, None).into())
        }
        OrbitFiling::None => None,
    }
}

fn orbit_color(color: conn_contract::ProjectIconColor) -> ProjectIconColor {
    use conn_contract::ProjectIconColor as C;
    match color {
        C::Gray => ProjectIconColor::Gray,
        C::Red => ProjectIconColor::Red,
        C::Orange => ProjectIconColor::Orange,
        C::Amber => ProjectIconColor::Amber,
        C::Yellow => ProjectIconColor::Yellow,
        C::Lime => ProjectIconColor::Lime,
        C::Green => ProjectIconColor::Green,
        C::Emerald => ProjectIconColor::Emerald,
        C::Teal => ProjectIconColor::Teal,
        C::Cyan => ProjectIconColor::Cyan,
        C::Sky => ProjectIconColor::Sky,
        C::Blue => ProjectIconColor::Blue,
        C::Indigo => ProjectIconColor::Indigo,
        C::Violet => ProjectIconColor::Violet,
        C::Purple => ProjectIconColor::Purple,
        C::Fuchsia => ProjectIconColor::Fuchsia,
        C::Pink => ProjectIconColor::Pink,
        C::Rose => ProjectIconColor::Rose,
    }
}

fn orbit_icon_of(icon: &HubProjectIcon) -> OrbitProjectIcon {
    match icon {
        HubProjectIcon::Lucide { name, color } => OrbitProjectIcon::Lucide {
            name: name.clone(),
            color: orbit_color(*color),
        },
        HubProjectIcon::Emoji(emoji) => OrbitProjectIcon::Emoji {
            emoji: emoji.clone(),
        },
        HubProjectIcon::Monogram { text, color } => OrbitProjectIcon::Monogram {
            text: text.clone(),
            color: orbit_color(*color),
        },
    }
}

fn contract_color(color: ProjectIconColor) -> conn_contract::ProjectIconColor {
    use conn_contract::ProjectIconColor as C;
    match color {
        ProjectIconColor::Gray => C::Gray,
        ProjectIconColor::Red => C::Red,
        ProjectIconColor::Orange => C::Orange,
        ProjectIconColor::Amber => C::Amber,
        ProjectIconColor::Yellow => C::Yellow,
        ProjectIconColor::Lime => C::Lime,
        ProjectIconColor::Green => C::Green,
        ProjectIconColor::Emerald => C::Emerald,
        ProjectIconColor::Teal => C::Teal,
        ProjectIconColor::Cyan => C::Cyan,
        ProjectIconColor::Sky => C::Sky,
        ProjectIconColor::Blue => C::Blue,
        ProjectIconColor::Indigo => C::Indigo,
        ProjectIconColor::Violet => C::Violet,
        ProjectIconColor::Purple => C::Purple,
        ProjectIconColor::Fuchsia => C::Fuchsia,
        ProjectIconColor::Pink => C::Pink,
        ProjectIconColor::Rose => C::Rose,
    }
}

fn hub_icon_of(icon: &OrbitProjectIcon) -> HubProjectIcon {
    match icon {
        OrbitProjectIcon::Lucide { name, color } => HubProjectIcon::Lucide {
            name: name.clone(),
            color: contract_color(*color),
        },
        OrbitProjectIcon::Emoji { emoji } => HubProjectIcon::Emoji(emoji.clone()),
        OrbitProjectIcon::Monogram { text, color } => HubProjectIcon::Monogram {
            text: text.clone(),
            color: contract_color(*color),
        },
    }
}

// ---------------------------------------------------------------------------
// Shared monogram and icon fallback rules
// ---------------------------------------------------------------------------

/// What a Project's icon slot shows (mirrors [`ProjectIconFace`]).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum FfiOrbitProjectIconFace {
    Lucide {
        name: String,
        color: FfiOrbitProjectIconColor,
    },
    Emoji {
        emoji: String,
    },
    /// The Project's own monogram icon, or the fallback derived from its label.
    Monogram {
        text: String,
        color: FfiOrbitProjectIconColor,
    },
}

impl From<ProjectIconFace> for FfiOrbitProjectIconFace {
    fn from(face: ProjectIconFace) -> Self {
        match face {
            ProjectIconFace::Lucide { name, color } => Self::Lucide {
                name,
                color: color.into(),
            },
            ProjectIconFace::Emoji(emoji) => Self::Emoji { emoji },
            ProjectIconFace::Monogram { text, color } => Self::Monogram {
                text,
                color: color.into(),
            },
        }
    }
}

impl From<FfiOrbitProjectIconColor> for ProjectIconColor {
    fn from(color: FfiOrbitProjectIconColor) -> Self {
        use FfiOrbitProjectIconColor as F;
        match color {
            F::Gray => Self::Gray,
            F::Red => Self::Red,
            F::Orange => Self::Orange,
            F::Amber => Self::Amber,
            F::Yellow => Self::Yellow,
            F::Lime => Self::Lime,
            F::Green => Self::Green,
            F::Emerald => Self::Emerald,
            F::Teal => Self::Teal,
            F::Cyan => Self::Cyan,
            F::Sky => Self::Sky,
            F::Blue => Self::Blue,
            F::Indigo => Self::Indigo,
            F::Violet => Self::Violet,
            F::Purple => Self::Purple,
            F::Fuchsia => Self::Fuchsia,
            F::Pink => Self::Pink,
            F::Rose => Self::Rose,
        }
    }
}

impl From<FfiOrbitProjectIcon> for OrbitProjectIcon {
    fn from(icon: FfiOrbitProjectIcon) -> Self {
        match icon {
            FfiOrbitProjectIcon::Lucide { name, color } => Self::Lucide {
                name,
                color: color.into(),
            },
            FfiOrbitProjectIcon::Emoji { emoji } => Self::Emoji { emoji },
            FfiOrbitProjectIcon::Monogram { text, color } => Self::Monogram {
                text,
                color: color.into(),
            },
        }
    }
}

/// The two-character uppercase monogram of `project_name`, shared by Desktop and iPhone
/// (wrapping [`conn_orbit::project_monogram`]).
#[must_use]
#[uniffi::export]
pub fn orbit_project_monogram(project_name: String) -> String {
    monogram::project_monogram(&project_name)
}

/// The color `project_name`'s monogram is drawn in (wrapping
/// [`conn_orbit::project_identity_color`]).
#[must_use]
#[uniffi::export]
pub fn orbit_project_identity_color(project_name: String) -> FfiOrbitProjectIconColor {
    monogram::project_identity_color(&project_name).into()
}

/// What a Project's icon slot shows: its own `icon`, else the monogram of its name (or slug when
/// the name is blank) in that label's color (wrapping [`conn_orbit::project_icon_face`]).
#[must_use]
#[uniffi::export]
pub fn orbit_project_icon_face(
    name: String,
    slug: String,
    icon: Option<FfiOrbitProjectIcon>,
) -> FfiOrbitProjectIconFace {
    let icon = icon.map(OrbitProjectIcon::from);
    monogram::project_icon_face(&name, &slug, icon.as_ref()).into()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use conn_orbit::gateway::{GatewayError, GatewayResponse};
    use conn_state::HubFiling;
    use serde_json::{Value, json};

    use super::*;
    use crate::orbit::tests::MockGateway;

    fn body(filings: Value, icon: Value) -> String {
        json!({"data": {
            "environments": ["env-a"],
            "projects": [
                {"id": 7, "slug": "acme", "name": "Acme", "icon": icon, "icon_revision": 1},
                {"id": 8, "slug": "beta", "name": "", "icon": null, "icon_revision": 0}
            ],
            "filings": filings,
            "limits": {"projects": 100, "filings": 100}
        }})
        .to_string()
    }

    fn filing(thread: &str, project: i64) -> Value {
        json!({"environment_id": "env-a", "thread_id": thread, "project_id": project,
               "updated_at": "2026-12-01T00:00:00Z"})
    }

    /// An [`OrbitCore`] answering each sync with the next `(status, body)` reply.
    fn core(
        replies: Vec<Result<(u16, String), GatewayError>>,
    ) -> (Arc<OrbitCore>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let mut replies = replies.into_iter();
        let transport = MockGateway::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            replies
                .next()
                .expect("one request per sync")
                .map(|(status, body)| GatewayResponse { status, body })
        });
        (
            OrbitCore::with_transport(transport).expect("OrbitCore"),
            calls,
        )
    }

    fn ok(body: String) -> Result<(u16, String), GatewayError> {
        Ok((200, body))
    }

    #[test]
    fn project_sync_cache_survives_a_cold_restart_for_the_confirmed_scope_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().to_string_lossy().into_owned();
        let emoji = json!({"kind": "emoji", "emoji": "🚀"});
        let (orbit, _) = core(vec![ok(body(json!([filing("t1", 7)]), emoji))]);
        orbit
            .set_project_cache_directory(path.clone())
            .expect("dir");
        assert_eq!(orbit.cached_project_identity(), None);

        // Unconfirmed: the live read still answers, nothing is written.
        let (unconfirmed, _) = core(vec![ok(body(json!([]), Value::Null))]);
        unconfirmed
            .set_project_cache_directory(path.clone())
            .expect("dir");
        let read = futures::executor::block_on(unconfirmed.sync_projects()).expect("sync");
        assert!(!read.persisted);
        assert_eq!(unconfirmed.cached_project_identity(), None);

        assert_eq!(
            orbit.confirm_project_cache_identity("hub-1".to_owned(), "user-1".to_owned()),
            Ok(None)
        );
        let first = futures::executor::block_on(orbit.sync_projects()).expect("sync");
        assert!(first.persisted);
        let active = orbit.cached_project_identity().expect("active");
        assert!(!active.from_disk);

        // A new process on the same directory.
        let (restarted, calls) = core(vec![]);
        restarted.set_project_cache_directory(path).expect("dir");
        assert_eq!(
            restarted.cached_project_identity(),
            None,
            "nothing before confirmation"
        );
        assert_eq!(
            restarted.confirm_project_cache_identity("hub-2".to_owned(), "user-1".to_owned()),
            Ok(None),
            "another Hub's Project 7 is not this one"
        );
        let cached = restarted
            .confirm_project_cache_identity("hub-1".to_owned(), "user-1".to_owned())
            .expect("ok")
            .expect("cached");
        assert!(cached.from_disk);
        assert_eq!(cached.snapshot, first.snapshot);
        assert_eq!(
            restarted.last_project_sync(),
            None,
            "the cache is not a live read"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0, "hydrating sends nothing");

        restarted.sign_out_project_cache();
        assert_eq!(restarted.cached_project_identity(), None);
        restarted.reset_project_cache();
        assert_eq!(restarted.cached_project_identity(), None);
    }

    #[test]
    fn project_sync_cache_refuses_bad_input_and_drops_the_scope_on_access_loss() {
        let lost = json!({"error": {"code": "node_access.required", "message": "no"}}).to_string();
        let (orbit, _) = core(vec![
            ok(body(json!([filing("t1", 7)]), Value::Null)),
            Err(GatewayError::Timeout),
            Ok((403, lost)),
        ]);
        assert!(matches!(
            orbit.set_project_cache_directory("relative/dir".to_owned()),
            Err(FfiError::InvalidInput { .. })
        ));
        assert!(matches!(
            orbit.confirm_project_cache_identity("hub-1".to_owned(), " ".to_owned()),
            Err(FfiError::InvalidInput { .. })
        ));
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().to_string_lossy().into_owned();
        orbit
            .set_project_cache_directory(path.clone())
            .expect("dir");
        orbit
            .confirm_project_cache_identity("hub-1".to_owned(), "user-1".to_owned())
            .expect("confirm");
        assert!(
            futures::executor::block_on(orbit.sync_projects())
                .expect("sync")
                .persisted
        );
        assert_eq!(std::fs::read_dir(dir.path()).expect("dir").count(), 1);

        assert!(matches!(
            futures::executor::block_on(orbit.sync_projects()),
            Err(FfiError::Orbit {
                reason: FfiOrbitErrorReason::Unreachable,
                ..
            })
        ));
        assert!(
            orbit.cached_project_identity().is_some(),
            "a timeout keeps the entry"
        );

        assert!(matches!(
            futures::executor::block_on(orbit.sync_projects()),
            Err(FfiError::Orbit {
                reason: FfiOrbitErrorReason::AccessRequired,
                ..
            })
        ));
        assert_eq!(orbit.cached_project_identity(), None, "access lost");
        assert_eq!(std::fs::read_dir(dir.path()).expect("dir").count(), 0);
        let (restarted, _) = core(vec![]);
        restarted.set_project_cache_directory(path).expect("dir");
        assert_eq!(
            restarted.confirm_project_cache_identity("hub-1".to_owned(), "user-1".to_owned()),
            Ok(None)
        );
    }

    #[test]
    fn project_sync_feeds_hub_filings_without_letting_station_override_it() {
        let snapshot = conn_orbit::decode_project_sync(
            &serde_json::from_str(&body(
                json!([filing("t1", 7)]),
                json!({"kind": "lucide", "name": "rocket", "color": "sky"}),
            ))
            .expect("json"),
        )
        .expect("valid");
        let cached = hub_filings_of(&snapshot, HubFilingsOrigin::Cached);
        let live = hub_filings_of(&snapshot, HubFilingsOrigin::Live);
        assert!(cached.is_cached() && !live.is_cached());
        assert_eq!(cached.filing_of("env-a", "t1"), HubFiling::Filed(7));
        assert_eq!(cached.filing_of("env-a", "t2"), HubFiling::Unfiled);
        assert_eq!(cached.filing_of("env-b", "t1"), HubFiling::Unknown);
        assert_eq!(
            cached.project(7).and_then(|p| p.icon.clone()),
            Some(HubProjectIcon::Lucide {
                name: "rocket".to_owned(),
                color: conn_contract::ProjectIconColor::Sky
            })
        );
        assert_eq!(cached.project(8).map(HubProject::label), Some("beta"));
    }

    #[test]
    fn project_sync_monogram_exports_match_the_shared_rules() {
        let mut checked = 0;
        for (name, expected) in [
            ("conn", "CN"),
            ("conn-gpui", "CG"),
            ("t3code", "T3"),
            ("orbit", "OT"),
            ("", "PR"),
            ("ＡＢＣ", "AC"),
        ] {
            assert_eq!(orbit_project_monogram(name.to_owned()), expected);
            checked += 1;
        }
        assert_eq!(checked, 6);
        assert_eq!(
            orbit_project_identity_color("conn".to_owned()),
            FfiOrbitProjectIconColor::Yellow
        );
        assert_eq!(
            orbit_project_icon_face("conn".to_owned(), "c".to_owned(), None),
            FfiOrbitProjectIconFace::Monogram {
                text: "CN".to_owned(),
                color: FfiOrbitProjectIconColor::Yellow
            }
        );
        assert_eq!(
            orbit_project_icon_face(
                "conn".to_owned(),
                "c".to_owned(),
                Some(FfiOrbitProjectIcon::Emoji {
                    emoji: "🚀".to_owned()
                })
            ),
            FfiOrbitProjectIconFace::Emoji {
                emoji: "🚀".to_owned()
            }
        );
        assert_eq!(
            orbit_project_icon_face(
                " ".to_owned(),
                "hello-rust".to_owned(),
                Some(FfiOrbitProjectIcon::Monogram {
                    text: "HI".to_owned(),
                    color: FfiOrbitProjectIconColor::Rose
                })
            ),
            FfiOrbitProjectIconFace::Monogram {
                text: "HI".to_owned(),
                color: FfiOrbitProjectIconColor::Rose
            }
        );
    }

    // -----------------------------------------------------------------------
    // The session's projection into the shell
    // -----------------------------------------------------------------------

    /// A transport answering by path, naming `hub` as the verified Hub it reached.
    struct HubGateway {
        hub: Option<String>,
        replies: std::sync::Mutex<std::collections::VecDeque<(u16, String)>>,
        me: std::sync::Mutex<(u16, String)>,
    }

    impl conn_orbit::gateway::GatewayTransport for HubGateway {
        fn send(
            &self,
            request: conn_orbit::gateway::GatewayRequest,
        ) -> conn_orbit::gateway::BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
            let (status, body) = if request.path == "/me" {
                self.me.lock().expect("me").clone()
            } else {
                self.replies
                    .lock()
                    .expect("replies")
                    .pop_front()
                    .expect("one reply per project-sync read")
            };
            Box::pin(async move { Ok(GatewayResponse { status, body }) })
        }

        fn hub_identity(&self) -> Option<String> {
            self.hub.clone()
        }
    }

    fn me(name: &str) -> (u16, String) {
        (
            200,
            json!({"data": {"id": 3, "name": name, "wireguard_ip": "10.44.0.9"}}).to_string(),
        )
    }

    fn hub_gateway(hub: Option<&str>, replies: Vec<(u16, String)>) -> Arc<HubGateway> {
        Arc::new(HubGateway {
            hub: hub.map(str::to_owned),
            replies: std::sync::Mutex::new(replies.into()),
            me: std::sync::Mutex::new(me("iphone")),
        })
    }

    fn orbit_over(gateway: &Arc<HubGateway>, dir: &Path) -> Arc<OrbitCore> {
        let orbit = OrbitCore::with_transport(Arc::clone(gateway) as _).expect("OrbitCore");
        orbit
            .set_project_cache_directory(dir.to_string_lossy().into_owned())
            .expect("dir");
        orbit
    }

    fn scope(hub: &str, account: &str) -> ConfirmedScope {
        ConfirmedScope::of(hub, 3, account).expect("scope")
    }

    fn read(orbit: &OrbitCore) -> Result<CachedSyncOutcome, CachedSyncError> {
        futures::executor::block_on(orbit.project_sync.sync())
    }

    fn shown(projected: Projected) -> Arc<HubFilings> {
        match projected {
            Projected::Shown(filings) => filings,
            other => panic!("expected Shown, got {other:?}"),
        }
    }

    /// A shell of environment `env-a` holding `t1` (Station filed it under Orbit Project 85,
    /// `mini`) and `t2`, both in Conn project `p1`.
    fn shell() -> conn_state::ShellState {
        let thread = |id: &str, station: Value| {
            conn_contract::from_json::<conn_contract::OrchestrationV2ThreadShell>(json!({
                "createdBy": "user", "creationSource": "web", "id": id, "projectId": "p1",
                "title": format!("Thread {id}"), "providerInstanceId": "claudeAgent",
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
                "runtimeMode": "full-access", "interactionMode": "default", "branch": null,
                "worktreePath": null,
                "lineage": {"rootThreadId": id, "parentThreadId": null,
                            "relationshipToParent": null},
                "forkedFrom": null, "activeProviderThreadId": null, "latestRunId": null,
                "activeRunId": null, "status": "idle", "pendingRuntimeRequest": null,
                "latestVisibleMessage": null, "latestUserMessageAt": null,
                "hasActionableProposedPlan": false, "itemCount": 0, "visibleItemCount": 0,
                "createdAt": "2026-11-13T09:00:00.000Z", "updatedAt": "2026-11-13T09:00:00.000Z",
                "archivedAt": null, "settledOverride": null, "settledAt": null,
                "deletedAt": null, "orbitProject": station
            }))
            .expect("thread")
        };
        let mut shell = conn_state::ShellState::from_parts(
            Vec::new(),
            vec![
                thread("t1", json!({"id": 85, "slug": "mini"})),
                thread("t2", Value::Null),
            ],
            Vec::new(),
            Some(1),
        );
        shell.name_environment("env-a");
        shell
    }

    /// The `(sidebar key, slug, label, icon)` of `thread` once `hub` is projected into the shell.
    fn row(
        hub: Option<Arc<HubFilings>>,
        thread: &str,
    ) -> (
        String,
        Option<String>,
        Option<String>,
        Option<FfiOrbitProjectIconFace>,
    ) {
        let mut shell = shell();
        shell.set_hub_filings(hub);
        let snapshot = crate::types::build_shell_snapshot(&shell, |_| None);
        let row = snapshot
            .threads
            .into_iter()
            .find(|t| t.id == thread)
            .expect("row");
        (
            row.sidebar_project_key,
            row.orbit_project_slug,
            row.orbit_project_label,
            row.orbit_project_icon,
        )
    }

    fn rocket() -> FfiOrbitProjectIconFace {
        FfiOrbitProjectIconFace::Emoji {
            emoji: "🚀".to_owned(),
        }
    }

    #[test]
    fn project_sync_projection_hydrates_the_confirmed_cache_into_thread_rows_on_a_cold_start() {
        let dir = tempfile::tempdir().expect("tempdir");
        let emoji = json!({"kind": "emoji", "emoji": "🚀"});
        let first = hub_gateway(None, vec![(200, body(json!([filing("t1", 7)]), emoji))]);
        let orbit = orbit_over(&first, dir.path());
        let mut projection = HubProjection::default();
        let generation = projection.generation();
        assert!(matches!(
            projection.confirm(&orbit.project_sync, &scope("hub-1", "iphone")),
            Projected::Kept
        ));
        let live = shown(projection.apply(generation, &orbit.project_sync, &read(&orbit)));
        assert!(!live.is_cached());

        // A new process: nothing is shown until the Hub confirms the scope.
        let restarted = orbit_over(&hub_gateway(None, vec![]), dir.path());
        let mut cold = HubProjection::default();
        assert_eq!(cold.status().shown, None);
        assert_eq!(
            row(cold.filings(), "t1"),
            (
                "orbit-project:85".to_owned(),
                Some("mini".to_owned()),
                Some("mini".to_owned()),
                Some(orbit_project_icon_face(
                    String::new(),
                    "mini".to_owned(),
                    None
                )),
            ),
            "without Hub identity the row keeps Station's filing"
        );
        assert!(matches!(
            cold.confirm(&restarted.project_sync, &scope("hub-1", "other")),
            Projected::Kept
        ));
        assert_eq!(cold.filings(), None, "another account's cache is not shown");
        let cached = shown(cold.confirm(&restarted.project_sync, &scope("hub-1", "iphone")));
        assert!(cached.is_cached());
        assert_eq!(
            cold.status(),
            FfiProjectIdentityStatus {
                confirmed: true,
                shown: Some(FfiProjectIdentityOrigin::Cached)
            }
        );
        assert_eq!(
            row(Some(Arc::clone(&cached)), "t1"),
            (
                "orbit-project:7".to_owned(),
                Some("acme".to_owned()),
                Some("Acme".to_owned()),
                Some(rocket())
            )
        );
        assert_eq!(
            row(Some(cached), "t2"),
            ("p1".to_owned(), None, None, None),
            "a covered environment without a filing is unfiled"
        );
    }

    #[test]
    fn project_sync_projection_replaces_cached_identity_with_live_reads_and_unfiles() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lucide = json!({"kind": "lucide", "name": "rocket", "color": "sky"});
        let seed = hub_gateway(
            None,
            vec![(200, body(json!([filing("t1", 7)]), lucide.clone()))],
        );
        let seeding = orbit_over(&seed, dir.path());
        let mut projection = HubProjection::default();
        let _ = projection.confirm(&seeding.project_sync, &scope("hub-1", "iphone"));
        let _ = projection.apply(0, &seeding.project_sync, &read(&seeding));

        let gateway = hub_gateway(
            None,
            vec![
                // Reassigned to Project 8, which has no icon and a blank name.
                (200, body(json!([filing("t1", 8)]), lucide.clone())),
                // The same again: nothing to show anew.
                (200, body(json!([filing("t1", 8)]), lucide.clone())),
                // Unfiled explicitly.
                (200, body(json!([]), lucide)),
            ],
        );
        let orbit = orbit_over(&gateway, dir.path());
        let mut projection = HubProjection::default();
        let cached = shown(projection.confirm(&orbit.project_sync, &scope("hub-1", "iphone")));
        assert!(
            projection.editable_projects().is_empty(),
            "a cached identity names no revision an edit may send"
        );
        assert_eq!(
            row(Some(cached), "t1").3,
            Some(FfiOrbitProjectIconFace::Lucide {
                name: "rocket".to_owned(),
                color: FfiOrbitProjectIconColor::Sky
            })
        );

        let generation = projection.generation();
        let live = shown(projection.apply(generation, &orbit.project_sync, &read(&orbit)));
        assert!(!live.is_cached(), "a live read replaces the cached index");
        let editable = projection.editable_projects();
        assert_eq!(
            editable
                .iter()
                .map(|p| (p.slug.as_str(), p.icon_revision))
                .collect::<Vec<_>>(),
            vec![("acme", 1), ("beta", 0)],
            "a live read names each Project's confirmed revision"
        );
        assert_eq!(
            editable[0].icon,
            Some(crate::orbit::FfiOrbitProjectIcon::Lucide {
                name: "rocket".to_owned(),
                color: FfiOrbitProjectIconColor::Sky
            })
        );
        assert_eq!(
            row(Some(live), "t1"),
            (
                "orbit-project:8".to_owned(),
                Some("beta".to_owned()),
                Some("beta".to_owned()),
                Some(FfiOrbitProjectIconFace::Monogram {
                    text: orbit_project_monogram("beta".to_owned()),
                    color: orbit_project_identity_color("beta".to_owned()),
                })
            ),
            "a blank name falls back to the slug and its shared monogram"
        );
        assert!(matches!(
            projection.apply(generation, &orbit.project_sync, &read(&orbit)),
            Projected::Kept
        ));
        let unfiled = shown(projection.apply(generation, &orbit.project_sync, &read(&orbit)));
        assert_eq!(
            row(Some(unfiled), "t1"),
            ("p1".to_owned(), None, None, None),
            "the Hub's unfiling never brings Station's older filing back"
        );
        assert_eq!(
            projection.status().shown,
            Some(FfiProjectIdentityOrigin::Live)
        );
    }

    #[test]
    fn project_sync_projection_rejects_superseded_and_out_of_order_answers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let gateway = hub_gateway(
            None,
            vec![
                (200, body(json!([filing("t1", 7)]), Value::Null)),
                (200, body(json!([filing("t1", 8)]), Value::Null)),
                (200, body(json!([]), Value::Null)),
            ],
        );
        let orbit = orbit_over(&gateway, dir.path());
        let mut projection = HubProjection::default();
        let _ = projection.confirm(&orbit.project_sync, &scope("hub-1", "iphone"));
        let generation = projection.generation();

        // Two reads finish in order in the reader but reach the projection out of order.
        let older = read(&orbit);
        let newer = read(&orbit);
        let shown_newer = shown(projection.apply(generation, &orbit.project_sync, &newer));
        assert!(matches!(
            projection.apply(generation, &orbit.project_sync, &older),
            Projected::Kept
        ));
        assert_eq!(projection.filings(), Some(shown_newer));
        assert_eq!(row(projection.filings(), "t1").0, "orbit-project:8");

        // A read started before a sign-out never lands after it.
        let in_flight = read(&orbit);
        assert!(matches!(
            projection.sign_out(&orbit.project_sync),
            Projected::Cleared
        ));
        assert!(matches!(
            projection.apply(generation, &orbit.project_sync, &in_flight),
            Projected::Kept
        ));
        assert_eq!(projection.filings(), None);

        // A transient failure keeps what is shown.
        let generation = projection.generation();
        let _ = projection.confirm(&orbit.project_sync, &scope("hub-1", "iphone"));
        assert!(
            projection.filings().is_some(),
            "the scope's cache shows again"
        );
        let timeout = Err(CachedSyncError::Sync(ProfileError::Unreachable(
            "timeout".to_owned(),
        )));
        assert!(matches!(
            projection.apply(generation, &orbit.project_sync, &timeout),
            Projected::Kept
        ));
        assert!(matches!(
            projection.apply(
                generation,
                &orbit.project_sync,
                &Err(CachedSyncError::Superseded)
            ),
            Projected::Kept
        ));
        assert!(projection.filings().is_some());
    }

    #[test]
    fn project_sync_projection_evicts_identity_on_sign_out_access_loss_and_identity_switch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let files = || std::fs::read_dir(dir.path()).expect("dir").count();
        let lost = json!({"error": {"code": "node_access.required", "message": "no"}}).to_string();
        let gateway = hub_gateway(
            None,
            vec![
                (200, body(json!([filing("t1", 7)]), Value::Null)),
                (403, lost),
                (200, body(json!([filing("t1", 7)]), Value::Null)),
            ],
        );
        let orbit = orbit_over(&gateway, dir.path());
        let mut projection = HubProjection::default();
        let _ = projection.confirm(&orbit.project_sync, &scope("hub-1", "iphone"));
        let generation = projection.generation();
        let _ = shown(projection.apply(generation, &orbit.project_sync, &read(&orbit)));
        assert_eq!(files(), 1);

        // 403: shown identity and the cached entry go.
        let denied = read(&orbit);
        assert!(matches!(
            projection.apply(generation, &orbit.project_sync, &denied),
            Projected::Cleared
        ));
        assert_eq!(files(), 0);
        assert_eq!(row(projection.filings(), "t1").1.as_deref(), Some("mini"));

        // Another account on the same Hub: what the first showed goes at once.
        let generation = projection.generation();
        let _ = shown(projection.apply(generation, &orbit.project_sync, &read(&orbit)));
        assert_eq!(files(), 1);
        assert!(matches!(
            projection.confirm(&orbit.project_sync, &scope("hub-1", "ipad")),
            Projected::Cleared
        ));
        assert_eq!(
            files(),
            1,
            "another account keeps its file, as a sign-out does"
        );
        assert!(
            matches!(
                projection.confirm(&orbit.project_sync, &scope("hub-1", "iphone")),
                Projected::Shown(_)
            ),
            "switching back shows the first account's cache"
        );

        // A replaced Hub: the old Hub's file is revoked, its Project ids name nothing here.
        assert!(matches!(
            projection.confirm(&orbit.project_sync, &scope("hub-2", "iphone")),
            Projected::Cleared
        ));
        assert_eq!(files(), 0);

        // Sign-out: unconfirmed until a Hub answer confirms an account again.
        let _ = projection.sign_out(&orbit.project_sync);
        assert_eq!(
            projection.status(),
            FfiProjectIdentityStatus {
                confirmed: false,
                shown: None
            }
        );
        assert_eq!(orbit.cached_project_identity(), None);
        let _ = projection.reset(&orbit.project_sync);
        assert_eq!(orbit.cached_project_identity(), None);
    }

    #[test]
    fn project_sync_projection_confirms_only_a_verified_hub_and_named_node() {
        assert_eq!(ConfirmedScope::of(" ", 3, "iphone"), None);
        assert_eq!(ConfirmedScope::of("hub", 3, " "), None);
        assert_eq!(
            ConfirmedScope::of(" hub ", 0, " iphone "),
            Some(ConfirmedScope {
                hub: "hub".to_owned(),
                account: "iphone".to_owned()
            })
        );
        assert_eq!(
            scope("hub", "iphone"),
            ConfirmedScope {
                hub: "hub#node=3".to_owned(),
                account: "iphone".to_owned()
            }
        );
    }

    struct Quiet;

    impl crate::session::SessionListener for Quiet {
        fn on_state(&self, _: crate::session::FfiSessionState) {}
        fn on_save(&self, _: Option<crate::types::FfiSavedSession>) {}
        fn on_shell_changed(&self, _: u64) {}
        fn on_thread(&self, _: u64, _: crate::types::FfiThreadSnapshot) {}
        fn on_error(&self, _: String) {}
        fn on_providers_changed(&self) {}
        fn on_thread_deleted(&self, _: u64, _: String) {}
    }

    #[test]
    fn project_sync_session_confirms_projects_and_signs_out_through_the_hub() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lost = json!({"error": {"code": "node_access.required", "message": "no"}}).to_string();
        let gateway = hub_gateway(
            Some("https://gateway.orbit#fleet-ca=ab"),
            vec![
                (200, body(json!([filing("t1", 7)]), Value::Null)),
                (200, body(json!([filing("t1", 7)]), Value::Null)),
            ],
        );
        let session = crate::session::ConnSession::with_orbit(
            OrbitCore::with_transport(Arc::clone(&gateway) as _).expect("OrbitCore"),
            None,
            Arc::new(Quiet),
        );
        assert!(matches!(
            session.set_project_cache_directory("relative".to_owned()),
            Err(FfiError::InvalidInput { .. })
        ));
        session
            .set_project_cache_directory(dir.path().to_string_lossy().into_owned())
            .expect("dir");
        assert_eq!(session.confirmed_account(), None);
        let status =
            futures::executor::block_on(session.refresh_project_identity()).expect("refresh");
        assert_eq!(
            status,
            FfiProjectIdentityStatus {
                confirmed: true,
                shown: Some(FfiProjectIdentityOrigin::Live)
            }
        );
        assert_eq!(session.confirmed_account().as_deref(), Some("iphone"));
        assert_eq!(std::fs::read_dir(dir.path()).expect("dir").count(), 1);
        assert_eq!(
            session
                .editable_project_icons()
                .iter()
                .map(|p| (p.slug.clone(), p.icon_revision))
                .collect::<Vec<_>>(),
            vec![("acme".to_owned(), 1), ("beta".to_owned(), 0)]
        );

        session.sign_out();
        assert_eq!(session.confirmed_account(), None);
        assert!(
            session.editable_project_icons().is_empty(),
            "a sign-out leaves nothing editable"
        );
        assert_eq!(
            session.project_identity_status(),
            FfiProjectIdentityStatus {
                confirmed: false,
                shown: None
            }
        );

        // The Hub confirms again, then withdraws the account on `/conn/me`.
        futures::executor::block_on(session.refresh_project_identity()).expect("refresh");
        *gateway.me.lock().expect("me") = (401, lost);
        assert!(futures::executor::block_on(session.refresh_project_identity()).is_err());
        assert_eq!(
            session.project_identity_status(),
            FfiProjectIdentityStatus {
                confirmed: false,
                shown: None
            }
        );
        assert_eq!(session.confirmed_account(), None);
    }

    #[test]
    fn project_sync_session_without_a_verified_hub_shows_live_reads_but_caches_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let gateway = hub_gateway(
            None,
            vec![(200, body(json!([filing("t1", 7)]), Value::Null))],
        );
        let session = crate::session::ConnSession::with_orbit(
            OrbitCore::with_transport(Arc::clone(&gateway) as _).expect("OrbitCore"),
            None,
            Arc::new(Quiet),
        );
        session
            .set_project_cache_directory(dir.path().to_string_lossy().into_owned())
            .expect("dir");
        let status =
            futures::executor::block_on(session.refresh_project_identity()).expect("refresh");
        assert_eq!(
            status,
            FfiProjectIdentityStatus {
                confirmed: false,
                shown: Some(FfiProjectIdentityOrigin::Live)
            }
        );
        assert_eq!(std::fs::read_dir(dir.path()).expect("dir").count(), 0);
        assert!(
            session.editable_project_icons().is_empty(),
            "an unconfirmed account edits nothing"
        );
    }
}
