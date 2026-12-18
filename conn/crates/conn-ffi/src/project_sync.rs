//! The confirmed Project identity cache and the shared Project monogram rules, for Swift.
//!
//! The host injects its application-support directory ([`OrbitCore::set_project_cache_directory`])
//! and confirms the Hub and account ([`OrbitCore::confirm_project_cache_identity`]); `conn-orbit`
//! owns the file format. Cached data is display data only: it never authorizes a request,
//! confirms a Hub or restores a session.
//!
//! [`hub_filings_of`] feeds a snapshot, live or cached, into `conn-state`'s [`HubFilings`] index.

use std::path::Path;

use conn_orbit::monogram::{self, ProjectIconFace};
use conn_orbit::{
    CachedOrigin, CachedProjectIdentity, CachedSyncError, OrbitProjectIcon, ProjectIconColor,
    ProjectSyncSnapshot,
};
use conn_state::{HubFilings, HubFilingsOrigin, HubProject, HubProjectIcon};

use crate::orbit::{
    FfiOrbitProjectIcon, FfiOrbitProjectIconColor, FfiOrbitProjectSyncSnapshot, OrbitCore,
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
}
