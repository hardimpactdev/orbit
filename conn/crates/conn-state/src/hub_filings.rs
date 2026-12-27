//! The Orbit Hub's thread filings (`GET /api/v1/project-sync`), indexed for the sidebar.
//!
//! The Hub is the authority on which Orbit Project a General thread is filed under. A client
//! builds one [`HubFilings`] per applied snapshot and hands it to [`crate::ShellState`], which
//! resolves every thread by `(environment, thread)` without scanning the snapshot.
//!
//! An environment the snapshot lists holds all of its filings: a thread there without a filing
//! is [`HubFiling::Unfiled`], and Conn Server's older `orbitProject` metadata never overrides that.
//! An environment the snapshot does not list is [`HubFiling::Unknown`]; only then may a client
//! fall back to what Conn Server reported.
//!
//! A client may hydrate an index from `conn-orbit`'s confirmed Project identity cache before the
//! first live read answers ([`HubFilings::cached`]). It resolves exactly like a live one, so a
//! cached `Unfiled` still blocks Conn Server's metadata, and it records its [`HubFilingsOrigin`] so a
//! client can tell display data from a confirmed live read. Cached filings are display data only:
//! they never authorize access, confirm a Hub or restore a session.
//!
//! Plain data in and out, so the iPhone app can share it.

use std::collections::{BTreeMap, HashMap};

/// A Project as the sidebar shows it: its Hub id, slug, display name and icon, with the icon
/// revision the Hub confirmed alongside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HubProject {
    pub id: i64,
    pub slug: String,
    pub name: String,
    /// `None` when the Project has no icon: the sidebar draws the name's monogram.
    pub icon: Option<HubProjectIcon>,
    /// The `icon_revision` the Hub's `project-sync` snapshot confirmed with [`Self::icon`]: the
    /// `expected_icon_revision` an icon edit names. `None` when no snapshot confirmed one; an
    /// edit then reads the Project from the Hub first and never assumes revision `0`.
    pub icon_revision: Option<i64>,
}

/// A Project icon the Hub serves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubProjectIcon {
    /// A named icon in one of the Project icon colors.
    Lucide {
        name: String,
        color: conn_contract::ProjectIconColor,
    },
    /// A single emoji.
    Emoji(String),
    /// One or two characters in one of the Project icon colors.
    Monogram {
        text: String,
        color: conn_contract::ProjectIconColor,
    },
}

impl HubProject {
    /// The name the sidebar shows: the display name, else the slug.
    #[must_use]
    pub fn label(&self) -> &str {
        if self.name.trim().is_empty() {
            &self.slug
        } else {
            &self.name
        }
    }
}

/// Where a thread is filed according to the Hub.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HubFiling {
    /// Filed under the Project with this id.
    Filed(i64),
    /// The environment is covered and holds no filing for the thread.
    Unfiled,
    /// The Hub says nothing about the thread's environment.
    Unknown,
}

/// Where a [`HubFilings`] index came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HubFilingsOrigin {
    /// A live `project-sync` read in this session.
    #[default]
    Live,
    /// The confirmed Project identity cache, for the scope the host has confirmed, until the
    /// first live read replaces it.
    Cached,
}

/// One Hub snapshot, indexed by environment and thread, and by Project.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HubFilings {
    origin: HubFilingsOrigin,
    /// Covered environments, each to its filings by thread id.
    environments: HashMap<String, HashMap<String, i64>>,
    projects: BTreeMap<i64, HubProject>,
    /// Filings per Project, over every covered environment.
    filed_per_project: BTreeMap<i64, usize>,
}

impl HubFilings {
    /// Indexes a snapshot: the environments it covers, its Projects and its filings as
    /// `(environment_id, thread_id, project_id)`. A filing in an environment the snapshot does
    /// not list, or naming a Project it does not hold, is dropped: such a snapshot was refused
    /// whole before it got here.
    #[must_use]
    pub fn new(
        environments: impl IntoIterator<Item = String>,
        projects: impl IntoIterator<Item = HubProject>,
        filings: impl IntoIterator<Item = (String, String, i64)>,
    ) -> Self {
        let mut index = Self {
            origin: HubFilingsOrigin::Live,
            environments: environments
                .into_iter()
                .map(|env| (env, HashMap::new()))
                .collect(),
            projects: projects.into_iter().map(|p| (p.id, p)).collect(),
            filed_per_project: BTreeMap::new(),
        };
        for (env, thread, project) in filings {
            if !index.projects.contains_key(&project) {
                continue;
            }
            if let Some(threads) = index.environments.get_mut(&env)
                && threads.insert(thread, project).is_none()
            {
                *index.filed_per_project.entry(project).or_default() += 1;
            }
        }
        index
    }

    /// Indexes a snapshot read back from the confirmed Project identity cache, with the same
    /// rules as [`Self::new`]. Call it only once the host has confirmed the cache's Hub and
    /// account; replace it with a live index as soon as a live read applies.
    #[must_use]
    pub fn cached(
        environments: impl IntoIterator<Item = String>,
        projects: impl IntoIterator<Item = HubProject>,
        filings: impl IntoIterator<Item = (String, String, i64)>,
    ) -> Self {
        Self {
            origin: HubFilingsOrigin::Cached,
            ..Self::new(environments, projects, filings)
        }
    }

    /// Where this index came from.
    #[must_use]
    pub fn origin(&self) -> HubFilingsOrigin {
        self.origin
    }

    /// Whether this index is cached display data rather than a live read.
    #[must_use]
    pub fn is_cached(&self) -> bool {
        self.origin == HubFilingsOrigin::Cached
    }

    /// Whether the snapshot holds every filing of `environment_id`.
    #[must_use]
    pub fn covers(&self, environment_id: &str) -> bool {
        self.environments.contains_key(environment_id)
    }

    /// Where `thread_id` of `environment_id` is filed.
    #[must_use]
    pub fn filing_of(&self, environment_id: &str, thread_id: &str) -> HubFiling {
        match self.environments.get(environment_id) {
            None => HubFiling::Unknown,
            Some(threads) => threads
                .get(thread_id)
                .map_or(HubFiling::Unfiled, |&id| HubFiling::Filed(id)),
        }
    }

    /// The Project with `id`.
    #[must_use]
    pub fn project(&self, id: i64) -> Option<&HubProject> {
        self.projects.get(&id)
    }

    /// Every Project, by id.
    pub fn projects(&self) -> impl Iterator<Item = &HubProject> {
        self.projects.values()
    }

    /// The Projects that hold at least one filing, by id, whether or not the client holds the
    /// filed threads (an older settled thread may not be loaded yet).
    pub fn filed_projects(&self) -> impl Iterator<Item = &HubProject> {
        self.filed_per_project
            .keys()
            .filter_map(|id| self.projects.get(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(id: i64, slug: &str) -> HubProject {
        HubProject {
            id,
            slug: slug.to_owned(),
            name: String::new(),
            icon: None,
            icon_revision: Some(0),
        }
    }

    #[test]
    fn covered_environments_tell_unfiled_from_unknown_and_same_thread_ids_stay_apart() {
        let hub = HubFilings::new(
            ["env-a".to_owned(), "env-b".to_owned()],
            [project(7, "acme"), project(8, "beta")],
            [
                ("env-a".to_owned(), "t1".to_owned(), 7),
                ("env-b".to_owned(), "t1".to_owned(), 8),
                ("env-c".to_owned(), "t9".to_owned(), 7),
                ("env-a".to_owned(), "t2".to_owned(), 99),
            ],
        );
        assert_eq!(hub.filing_of("env-a", "t1"), HubFiling::Filed(7));
        assert_eq!(hub.filing_of("env-b", "t1"), HubFiling::Filed(8));
        assert_eq!(hub.filing_of("env-a", "t2"), HubFiling::Unfiled);
        assert_eq!(hub.filing_of("env-c", "t9"), HubFiling::Unknown);
        assert!(hub.covers("env-b") && !hub.covers("env-c"));
        let filed: Vec<i64> = hub.filed_projects().map(|p| p.id).collect();
        assert_eq!(filed, [7, 8]);
        assert_eq!(hub.project(8).map(HubProject::label), Some("beta"));
        assert_eq!(hub.origin(), HubFilingsOrigin::Live);
    }

    #[test]
    fn cached_hub_filings_resolve_like_live_ones_and_say_where_they_came_from() {
        let parts = || {
            (
                ["env-a".to_owned()],
                [project(7, "acme"), project(8, "beta")],
                [
                    ("env-a".to_owned(), "t1".to_owned(), 7),
                    ("env-a".to_owned(), "t2".to_owned(), 8),
                ],
            )
        };
        let (envs, projects, filings) = parts();
        let live = HubFilings::new(envs, projects, filings);
        let (envs, projects, filings) = parts();
        let cached = HubFilings::cached(envs, projects, filings);
        assert!(cached.is_cached() && !live.is_cached());
        assert_eq!(cached.origin(), HubFilingsOrigin::Cached);
        let mut resolved = 0;
        for (env, thread) in [
            ("env-a", "t1"),
            ("env-a", "t2"),
            ("env-a", "thread3"),
            ("env-z", "t1"),
        ] {
            assert_eq!(cached.filing_of(env, thread), live.filing_of(env, thread));
            resolved += 1;
        }
        assert_eq!(resolved, 4);
        assert_eq!(cached.filing_of("env-a", "thread3"), HubFiling::Unfiled);
        assert_eq!(cached.filing_of("env-z", "t1"), HubFiling::Unknown);
        assert!(cached.projects().eq(live.projects()));
        assert!(cached.filed_projects().eq(live.filed_projects()));
    }
}
