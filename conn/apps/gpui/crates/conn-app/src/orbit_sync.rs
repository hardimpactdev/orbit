//! Orbit Nodes, Instances, profile, workspace, theme, and desktop settings sync controller.
//!
//! Bridges [`conn_desktop::orbit::OrbitProfileClient`] and [`conn_desktop::orbit::OrbitFleetClient`]
//! (running on [`crate::live::RT`]) with [`crate::app::ConnApp`]'s UI state, active server
//! switching, workspace rail, custom theme catalog, Command Palette (`⌘K`), and Settings modal.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use conn_desktop::orbit::projects::{OrbitProjectIcon, ProjectSyncChanges, ProjectSyncSnapshot};
use conn_desktop::orbit::{
    CachedOrigin, CachedProjectSync, CachedSyncError, CachedSyncOutcome, ProjectIdentityCache,
};
use conn_state::{HubFilings, HubFilingsOrigin, HubProject, HubProjectIcon};

use conn_desktop::orbit::{
    APPEARANCE_SECTION, DESKTOP_DEVICE_SECTION, OrbitFleet, OrbitFleetClient, OrbitInstanceRoute,
    OrbitNode, OrbitPanelDescriptor, OrbitProfile, OrbitProfileClient, OrbitProfileSettings,
    OrbitProjectsClient, OrbitSessionStore, OrbitSyncSnapshot, OrbitWorkspace, PANELS_SECTION,
    PROFILE_SCHEMA_VERSION, ProfileAppearance, ProfileAppearanceMode, ProfileError,
    ProfilePanelsSection, ProfileThemeAppearance, ProfileThemeSlot, SectionMeta, SectionPatch,
    ThemeSlotSource, extract_section, merge_appearance, merge_device_section,
    parse_profile_appearance, parse_profile_device_section, parse_profile_panels, to_gateway_form,
};
use conn_theme::{Appearance, Rgba, ThemeDefinition, theme_from_role_colors};
use serde_json::{Map, Value, json};

pub(crate) use conn_settings_ui::{
    LinkedEnvironmentInfo, LinkedEnvironmentState, OrbitSettingsInfo, OrbitSyncStatus,
};

/// Full result returned by a background Orbit Gateway sync fetch.
#[derive(Clone, Debug)]
pub(crate) struct OrbitFetchResult {
    pub(crate) node: OrbitNode,
    pub(crate) profiles: Vec<OrbitProfile>,
    pub(crate) settings: Option<OrbitProfileSettings>,
    pub(crate) fleet: OrbitFleet,
    /// The Hub's `project-sync` read that went with this fetch: `None` when none was asked for,
    /// an error when it failed (the last valid snapshot stays applied).
    pub(crate) project_sync: Option<ProjectSyncRead>,
    /// The Hub and account this fetch's successful `/conn/me` answer confirmed.
    pub(crate) confirmed: Option<ConfirmedHubAccount>,
}

/// One `GET /api/v1/project-sync` read for the sidebar, tagged with the reader generation it
/// was started under, so an answer read for a replaced Hub identity is dropped.
#[derive(Clone, Debug)]
pub(crate) struct ProjectSyncRead {
    pub(crate) generation: u64,
    pub(crate) outcome: Result<CachedSyncOutcome, CachedSyncError>,
}

/// The Hub and account a profile fetch confirmed, the scope of the Project identity cache.
///
/// `hub` names the Hub the answering connection reached: the Gateway origin and its Fleet Root
/// CA's key identifier, read from the TLS chain the platform verifier accepted
/// ([`conn_desktop::orbit::hub_identity`]). Every Gateway has its own Fleet Root, so a replaced
/// Hub is another identity even behind the same origin and for the same node name. `account` is
/// the subject that Hub authenticated: the calling node `GET /conn/me` (or `PUT /conn/me/profile`)
/// named in a successful answer. Neither is ever a Project id, a Project's display name or
/// anything read back from a cached session: only a live, verified Hub answer confirms them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConfirmedHubAccount {
    hub: String,
    account: String,
}

impl ConfirmedHubAccount {
    /// The scope a successful `/conn/me` answer confirmed, `hub` being the identity of the Hub
    /// that answered ([`OrbitProfileClient::hub_identity`]). `None` when the answer names no node:
    /// nothing is confirmed then. An Orbit Node id the answer carries (older Gateways send one)
    /// is part of the Hub identity too.
    #[must_use]
    pub(crate) fn of(hub: &str, confirmed_node: &OrbitNode) -> Option<Self> {
        let hub = hub.trim();
        let account = confirmed_node.name.trim();
        if hub.is_empty() || account.is_empty() {
            return None;
        }
        let hub = match confirmed_node.id {
            0 => hub.to_owned(),
            id => format!("{hub}#node={id}"),
        };
        Some(Self {
            hub,
            account: account.to_owned(),
        })
    }

    /// The scope `client`'s successful answer naming `confirmed_node` confirmed. `None` when the
    /// connection that answered named no Hub (no verified TLS chain with a Fleet CA key id):
    /// the cache is then neither read nor written, and only live reads show.
    #[must_use]
    pub(crate) fn of_answer(
        client: &OrbitProfileClient,
        confirmed_node: &OrbitNode,
    ) -> Option<Self> {
        Self::of(&client.hub_identity()?, confirmed_node)
    }

    fn scope(&self) -> conn_desktop::orbit::CacheScope {
        conn_desktop::orbit::CacheScope {
            hub_identity: self.hub.clone(),
            account_identity: self.account.clone(),
        }
    }
}

/// A reader handed to a background fetch, with the generation it was started under.
#[derive(Clone, Debug)]
pub(crate) struct ProjectSyncReader {
    sync: CachedProjectSync,
    generation: u64,
}

impl ProjectSyncReader {
    /// Confirms `who` in the reader's cache, so the read that follows records its answer.
    pub(crate) fn confirm(&self, who: &ConfirmedHubAccount) {
        self.sync.with_cache(|cache| confirm_scope(cache, who));
    }

    /// The generation this reader was started under.
    #[must_use]
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Reads one `project-sync` snapshot.
    pub(crate) async fn read(self) -> ProjectSyncRead {
        ProjectSyncRead {
            generation: self.generation,
            outcome: self.sync.sync().await,
        }
    }
}

/// Confirms `who` in `cache`. When the Hub changed (replaced, or another Fleet Root behind the
/// origin), the replaced Hub's file is revoked first: its Project ids name nothing on the new Hub,
/// so it must never be read back. Another account on the same Hub keeps its file, as a sign-out
/// does.
fn confirm_scope(cache: &mut ProjectIdentityCache, who: &ConfirmedHubAccount) {
    if let Ok(ticket) = cache.ticket()
        && ticket.scope().hub_identity != who.hub
    {
        let _ = cache.revoke(&ticket);
    }
    cache.confirm_hub(&who.hub);
    cache.confirm_account(&who.account);
}

/// What applying a read or an identity change did to the displayed Project identity.
#[derive(Clone, Debug)]
pub(crate) enum ProjectSyncApplied {
    /// Nothing the sidebar shows changed.
    Kept,
    /// Show this index: a live snapshot, or the confirmed scope's cached one.
    Shown(Arc<HubFilings>),
    /// The displayed identity was withdrawn (authorization lost, account switched or signed
    /// out): show none.
    Cleared,
}

/// Whether `error` is the Hub refusing this caller (`401`/`403`), not a transient failure.
#[must_use]
pub(crate) fn authorization_withdrawn(error: &ProfileError) -> bool {
    matches!(
        error,
        ProfileError::Gateway {
            status: 401 | 403,
            ..
        }
    )
}

/// The Gateway a [`HubProjectSync`] reads and writes the Hub's Projects through.
#[derive(Clone)]
struct HubGateway(Arc<dyn conn_desktop::orbit::GatewayTransport>);

impl std::fmt::Debug for HubGateway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubGateway").finish_non_exhaustive()
    }
}

/// The Hub's projects, icons and thread filings (`GET /api/v1/project-sync`), as the sidebar
/// and header read them. Wraps [`CachedProjectSync`], which applies only a whole valid snapshot
/// and records it for the confirmed Hub and account, so a cold start shows that scope's cached
/// identity ([`HubFilings::is_cached`]) until a live read replaces it. Indexed once per applied
/// snapshot ([`HubFilings`]), so rows never scan the snapshot.
///
/// A transient failure keeps what is shown. A `401`/`403`, another confirmed account, a sign-out
/// or another Hub identity clears it.
#[derive(Clone, Debug, Default)]
pub(crate) struct HubProjectSync {
    /// The reader for the current Hub identity, once one was started.
    reader: Option<CachedProjectSync>,
    /// The Gateway the reader reads through; Project icon writes go through it too.
    transport: Option<HubGateway>,
    /// The Orbit Node this reader reads for; a different Node is another Hub identity.
    identity: Option<i64>,
    /// The Hub and account the last profile fetch confirmed.
    confirmed: Option<ConfirmedHubAccount>,
    /// Bumped with every new reader: answers started under an older one are dropped.
    generation: u64,
    /// The snapshot shown, indexed: live, or cached for the confirmed scope.
    filings: Option<Arc<HubFilings>>,
    /// What the last applied snapshot changed (for logs and tests).
    last_changes: Option<ProjectSyncChanges>,
}

impl HubProjectSync {
    /// The reader to start a read with. Builds the live reader on first use; `None` when the
    /// Gateway client cannot be built (or, in tests, none was installed).
    pub(crate) fn reader(&mut self) -> Option<ProjectSyncReader> {
        if self.reader.is_none() && !cfg!(test) {
            let gateway: Arc<dyn conn_desktop::orbit::GatewayTransport> =
                Arc::new(conn_desktop::orbit::OrbitGateway::new().ok()?);
            let cache = OrbitSessionStore::project_identity_cache_dir()
                .map_or_else(ProjectIdentityCache::memory_only, ProjectIdentityCache::new);
            self.reader = Some(CachedProjectSync::new(Arc::clone(&gateway), cache));
            self.transport = Some(HubGateway(gateway));
        }
        self.reader.clone().map(|sync| ProjectSyncReader {
            sync,
            generation: self.generation,
        })
    }

    /// Reads through `transport` with a memory-only cache from now on, as a new Hub identity
    /// would.
    #[cfg(test)]
    pub(crate) fn install(&mut self, transport: Arc<dyn conn_desktop::orbit::GatewayTransport>) {
        self.install_with_cache(transport, ProjectIdentityCache::memory_only());
    }

    /// Reads through `transport` and keeps confirmed answers in `cache`, as a cold start would.
    #[cfg(test)]
    pub(crate) fn install_with_cache(
        &mut self,
        transport: Arc<dyn conn_desktop::orbit::GatewayTransport>,
        cache: ProjectIdentityCache,
    ) {
        self.reader = Some(CachedProjectSync::new(Arc::clone(&transport), cache));
        self.transport = Some(HubGateway(transport));
        self.confirmed = None;
        self.generation += 1;
    }

    /// The client a Project icon write goes through: the Gateway of the current Hub identity,
    /// with the generation it was started under. `None` when no Gateway can be built.
    pub(crate) fn icon_writer(
        &mut self,
    ) -> Option<(conn_desktop::orbit::OrbitProjectsClient, u64)> {
        if self.transport.is_none() {
            self.reader()?;
        }
        let transport = Arc::clone(&self.transport.as_ref()?.0);
        Some((
            conn_desktop::orbit::OrbitProjectsClient::new(transport),
            self.generation,
        ))
    }

    /// The generation answers are read under: bumped by every new Hub identity.
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// The Orbit Node the profile fetch reported. A different one than the reader was read for
    /// is a new Hub identity: its filings say nothing about the old one's, so the old snapshot
    /// goes, the cache forgets the confirmed scope, answers in flight for the old one are dropped
    /// and a fresh reader starts. Returns whether the identity was replaced.
    pub(crate) fn set_identity(&mut self, node_id: i64) -> bool {
        if self.identity == Some(node_id) {
            return false;
        }
        let replaced = self.identity.is_some();
        self.identity = Some(node_id);
        if !replaced {
            return false;
        }
        self.generation += 1;
        if let Some(reader) = &self.reader {
            let replaced_scope = self.confirmed.as_ref().map(ConfirmedHubAccount::scope);
            reader.with_cache(|cache| {
                // The replaced Hub's file goes too, while the cache still holds its scope (a
                // fetch for the new Hub may already have confirmed the new one: that stays).
                if let Ok(ticket) = cache.ticket()
                    && Some(ticket.scope()) == replaced_scope.as_ref()
                {
                    let _ = cache.revoke(&ticket);
                }
                cache.reset();
            });
        }
        if !cfg!(test) {
            self.reader = None;
            self.transport = None;
        }
        self.confirmed = None;
        self.last_changes = None;
        self.filings = None;
        true
    }

    /// The Hub confirmed `who` (a successful profile fetch). Another account or Hub than the one
    /// confirmed before clears what is shown at once. With nothing shown, the confirmed scope's
    /// cached identity is shown until a live read replaces it. Never call it with anything but
    /// the scope a live Hub answer confirmed.
    pub(crate) fn confirm(&mut self, who: &ConfirmedHubAccount) -> ProjectSyncApplied {
        let switched = self.confirmed.as_ref().is_some_and(|before| before != who);
        self.confirmed = Some(who.clone());
        if switched {
            self.filings = None;
            self.last_changes = None;
        }
        let cached = self.reader.as_ref().and_then(|reader| {
            reader.with_cache(|cache| {
                confirm_scope(cache, who);
                cache.hydrate().ok().flatten()
            })
        });
        match cached {
            Some(entry) if self.filings.is_none() => {
                let origin = match entry.origin {
                    CachedOrigin::Disk => HubFilingsOrigin::Cached,
                    CachedOrigin::Live => HubFilingsOrigin::Live,
                };
                let filings = Arc::new(hub_filings_of(&entry.snapshot, origin));
                self.filings = Some(Arc::clone(&filings));
                ProjectSyncApplied::Shown(filings)
            }
            _ if switched => ProjectSyncApplied::Cleared,
            _ => ProjectSyncApplied::Kept,
        }
    }

    /// The Hub no longer recognizes the account (a `401`/`403` on the profile fetch): nothing is
    /// read from or written to its cache until an account is confirmed again, and nothing it
    /// showed stays.
    pub(crate) fn sign_out(&mut self) -> ProjectSyncApplied {
        if let Some(reader) = &self.reader {
            reader.with_cache(ProjectIdentityCache::sign_out);
        }
        self.confirmed = None;
        self.last_changes = None;
        match self.filings.take() {
            Some(_) => ProjectSyncApplied::Cleared,
            None => ProjectSyncApplied::Kept,
        }
    }

    /// Applies a finished read. A live snapshot replaces what is shown, cached or live. A
    /// transient failure, or an answer for a replaced identity, keeps it. A `401`/`403` clears it
    /// (the cache has already revoked the scope's entry).
    pub(crate) fn apply(&mut self, read: ProjectSyncRead) -> ProjectSyncApplied {
        if read.generation != self.generation {
            return ProjectSyncApplied::Kept;
        }
        let outcome = match read.outcome {
            Ok(outcome) => outcome,
            Err(CachedSyncError::Sync(error)) if authorization_withdrawn(&error) => {
                eprintln!("conn: Orbit project-sync refused, clearing Project identity: {error}");
                self.last_changes = None;
                return match self.filings.take() {
                    Some(_) => ProjectSyncApplied::Cleared,
                    None => ProjectSyncApplied::Kept,
                };
            }
            Err(error) => {
                eprintln!("conn: Orbit project-sync failed, keeping the last snapshot: {error}");
                return ProjectSyncApplied::Kept;
            }
        };
        let live_shown = self.filings.as_ref().is_some_and(|f| !f.is_cached());
        if live_shown && outcome.changes.is_empty() {
            self.last_changes = Some(outcome.changes);
            return ProjectSyncApplied::Kept;
        }
        let filings = Arc::new(hub_filings_of(&outcome.snapshot, HubFilingsOrigin::Live));
        self.filings = Some(Arc::clone(&filings));
        self.last_changes = Some(outcome.changes);
        ProjectSyncApplied::Shown(filings)
    }

    /// The shown snapshot's index.
    pub(crate) fn filings(&self) -> Option<&Arc<HubFilings>> {
        self.filings.as_ref()
    }

    /// What the last applied read changed.
    #[cfg(test)]
    pub(crate) fn last_changes(&self) -> Option<&ProjectSyncChanges> {
        self.last_changes.as_ref()
    }
}

/// Indexes a validated snapshot for the sidebar, as `origin` says it was read: by
/// `(environment, thread)` and by Project.
#[must_use]
pub(crate) fn hub_filings_of(
    snapshot: &ProjectSyncSnapshot,
    origin: HubFilingsOrigin,
) -> HubFilings {
    let environments = snapshot.environments.iter().cloned();
    let projects = snapshot.projects.iter().map(|project| HubProject {
        id: project.id,
        slug: project.slug.clone(),
        name: project.name.clone(),
        icon: project.icon.as_ref().and_then(hub_icon_of),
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

/// The Gateway's icon in Conn's palette type; both name the same colors. An icon whose color
/// Conn does not know shows the name's monogram.
fn hub_icon_of(icon: &OrbitProjectIcon) -> Option<HubProjectIcon> {
    let color = |color: &conn_desktop::orbit::projects::ProjectIconColor| {
        serde_json::to_value(color)
            .ok()
            .and_then(|value| serde_json::from_value::<conn_contract::ProjectIconColor>(value).ok())
    };
    Some(match icon {
        OrbitProjectIcon::Lucide { name, color: c } => HubProjectIcon::Lucide {
            name: name.clone(),
            color: color(c)?,
        },
        OrbitProjectIcon::Emoji { emoji } => HubProjectIcon::Emoji(emoji.clone()),
        OrbitProjectIcon::Monogram { text, color: c } => HubProjectIcon::Monogram {
            text: text.clone(),
            color: color(c)?,
        },
    })
}

/// App-owned Orbit Nodes/Instances + profile sync state.
#[derive(Clone, Debug)]
pub(crate) struct OrbitSyncState {
    pub(crate) binding_generation: u64,
    pub(crate) status: OrbitSyncStatus,
    pub(crate) node: Option<OrbitNode>,
    pub(crate) profiles: Vec<OrbitProfile>,
    pub(crate) fleet: OrbitFleet,
    pub(crate) sessions: OrbitSessionStore,
    pub(crate) active_server_id: Option<String>,
    pub(crate) connecting_server_id: Option<String>,
    /// Whether the active primary Orbit connection may automatically fetch a fresh held session
    /// once if the server rejects its bearer. True for cached or previously-connected bearers;
    /// cleared while a freshly-paired bearer has not yet connected so a rejecting server cannot
    /// trigger a hot-loop.
    pub(crate) primary_can_repair_auth: bool,
    /// Counts the held-session reads `connect_orbit_target` starts; only the latest may connect.
    pub(crate) target_read_generation: u64,
    /// The latest of those reads while it runs; a replacing read or connection aborts it, which
    /// stops its polls.
    pub(crate) target_read: Option<tokio::task::AbortHandle>,
    pub(crate) waking_instance_id: Option<i64>,
    pub(crate) notice: Option<String>,
    pub(crate) workspaces: Vec<OrbitWorkspace>,
    pub(crate) custom_themes: Vec<ThemeDefinition>,
    /// Synced web panel descriptors from the bound Conn profile's `panels` section (shared across
    /// desktop and mobile devices, cached locally in [`OrbitSyncSnapshot`] for instant cold boot).
    pub(crate) profile_panels: Vec<OrbitPanelDescriptor>,
    pub(crate) snapshot: OrbitSyncSnapshot,
    /// Conn reads its panels from the Orbit profile, so a packaged panel's place waits for a
    /// live or cached profile. Off when Orbit sync is off: then no profile ever arrives.
    pub(crate) awaits_profile: bool,
    /// Active light and dark theme ids last synced with the profile.
    pub(crate) light_theme_id: String,
    pub(crate) dark_theme_id: String,
    /// The Hub's projects, icons and thread filings for the sidebar.
    pub(crate) project_sync: HubProjectSync,
}

impl Default for OrbitSyncState {
    fn default() -> Self {
        let snapshot = if cfg!(test) {
            OrbitSyncSnapshot::default()
        } else {
            OrbitSyncSnapshot::default_path()
                .map(|p| OrbitSyncSnapshot::load_from(&p))
                .unwrap_or_default()
        };
        let sessions = if cfg!(test) {
            OrbitSessionStore::default()
        } else {
            OrbitSessionStore::load_default()
        };
        let workspaces = snapshot.workspaces.clone();
        let profile_panels = snapshot.panels.clone();
        let mut custom_themes = Vec::new();
        let mut light_theme_id = "t3-code-light".to_owned();
        let mut dark_theme_id = "dark-mono".to_owned();
        if let Some(base) = &snapshot.appearance_base
            && let Some(parsed) = parse_profile_appearance(&Value::Object(base.clone()))
        {
            custom_themes = themes_from_profile_appearance(&parsed);
            light_theme_id = normalize_slot_theme_id(&parsed.themes.light, Appearance::Light);
            dark_theme_id = normalize_slot_theme_id(&parsed.themes.dark, Appearance::Dark);
        }
        Self {
            status: OrbitSyncStatus::Idle,
            node: None,
            profiles: Vec::new(),
            fleet: OrbitFleet::default(),
            sessions,
            active_server_id: None,
            connecting_server_id: None,
            primary_can_repair_auth: true,
            target_read_generation: 0,
            target_read: None,
            waking_instance_id: None,
            notice: None,
            workspaces,
            custom_themes,
            binding_generation: 0,
            profile_panels,
            snapshot,
            awaits_profile: orbit_sync_enabled_by_env(),
            light_theme_id,
            dark_theme_id,
            project_sync: HubProjectSync::default(),
        }
    }
}

impl OrbitSyncState {
    pub(crate) fn profile_panel_section(&self) -> Option<ProfilePanelsSection> {
        self.snapshot
            .panels_base
            .as_ref()
            .and_then(|raw| parse_profile_panels(&Value::Object(raw.clone())))
    }

    /// What the panel catalogue knows of the profile: the live one, the last cached one, an
    /// unbound Node's (no panel rows) or, before any of those, nothing yet.
    #[must_use]
    pub(crate) fn panel_profile_known(&self) -> bool {
        !self.awaits_profile || self.node.is_some() || self.snapshot.profile_id.is_some()
    }

    /// Builds the summary passed into Settings → Connections.
    #[must_use]
    pub(crate) fn settings_info(&self, connected_server_url: Option<&str>) -> OrbitSettingsInfo {
        let active_server_id = self.active_server_id.clone().or_else(|| {
            connected_server_url
                .and_then(|url| self.fleet.find_by_url(url))
                .map(|target| target.server_id.clone())
        });
        let mut section_changes = Vec::new();
        if let Some(line) =
            format_section_change("Appearance", self.snapshot.appearance_meta.as_ref())
        {
            section_changes.push(line);
        }
        if let Some(line) =
            format_section_change("Desktop settings", self.snapshot.desktop_meta.as_ref())
        {
            section_changes.push(line);
        }
        if let Some(line) = format_section_change("Panels", self.snapshot.panels_meta.as_ref()) {
            section_changes.push(line);
        }
        let has_backup =
            self.snapshot.appearance_backup.is_some() || self.snapshot.desktop_backup.is_some();

        OrbitSettingsInfo {
            status: self.status.clone(),
            local_node_name: self.node.as_ref().map(|n| n.name.clone()),
            active_profile_id: self.active_profile_id(),
            profiles: self.profiles.clone(),
            prefs: self.snapshot.prefs.clone(),
            fleet: self.fleet.clone(),
            active_server_id,
            connecting_server_id: self.connecting_server_id.clone(),
            waking_instance_id: self.waking_instance_id,
            paired_server_ids: self.sessions.sessions.keys().cloned().collect(),
            section_changes,
            has_backup,
            notice: self.notice.clone(),
            linked_environments: Vec::new(),
            linked_instance_ids: Vec::new(),
        }
    }

    /// Active Orbit profile id from the live node or cached snapshot.
    #[must_use]
    pub(crate) fn active_profile_id(&self) -> Option<i64> {
        match &self.node {
            Some(node) => node.profile.as_ref().map(|p| p.id),
            None => self.snapshot.profile_id,
        }
    }

    /// Persists the local profile sync snapshot to disk if a config path is available.
    pub(crate) fn persist_snapshot(&self) {
        if cfg!(test) {
            return;
        }
        if let Some(path) = OrbitSyncSnapshot::default_path()
            && let Err(err) = self.snapshot.save_to(&path)
        {
            eprintln!("orbit sync: failed to save snapshot: {err}");
        }
    }

    /// Persists the local Orbit Node/Instance bearer session cache to disk (`0600`).
    pub(crate) fn persist_sessions(&self) {
        if cfg!(test) {
            return;
        }
        if let Err(err) = self.sessions.save_default() {
            eprintln!("orbit sync: failed to save sessions: {err}");
        }
    }

    /// Saves a local backup of current appearance + desktop settings before a forced pull.
    pub(crate) fn backup_local_sections(
        &mut self,
        current_theme: Option<&ThemeDefinition>,
        reduce_transparency: bool,
    ) {
        if let Some(theme) = current_theme {
            self.snapshot.appearance_backup = Some(self.build_appearance_document(theme));
        }
        self.snapshot.desktop_backup =
            Some(self.build_desktop_settings_document(reduce_transparency));
        self.snapshot.backup_saved_at_unix = Some(now_unix_secs());
        self.persist_snapshot();
    }

    /// Restores the last local backup (returning theme + reduce_transparency effects and the
    /// raw backup documents to push back to Orbit).
    pub(crate) fn take_backup_restore(
        &mut self,
        current_appearance: Appearance,
    ) -> Option<(
        OrbitAdoptEffects,
        Option<Map<String, Value>>,
        Option<Map<String, Value>>,
    )> {
        let app_backup = self.snapshot.appearance_backup.take();
        let desktop_backup = self.snapshot.desktop_backup.take();
        self.snapshot.backup_saved_at_unix = None;
        if app_backup.is_none() && desktop_backup.is_none() {
            return None;
        }
        let mut effects = OrbitAdoptEffects::default();
        if let Some(raw_app) = &app_backup
            && let Some(parsed) = parse_profile_appearance(&Value::Object(raw_app.clone()))
        {
            self.custom_themes = themes_from_profile_appearance(&parsed);
            self.light_theme_id = normalize_slot_theme_id(&parsed.themes.light, Appearance::Light);
            self.dark_theme_id = normalize_slot_theme_id(&parsed.themes.dark, Appearance::Dark);
            let target_app = match parsed.mode {
                ProfileAppearanceMode::Light => Appearance::Light,
                ProfileAppearanceMode::Dark => Appearance::Dark,
                ProfileAppearanceMode::System => current_appearance,
            };
            effects.follow_system = matches!(parsed.mode, ProfileAppearanceMode::System);
            effects.theme_id = Some(match target_app {
                Appearance::Light => self.light_theme_id.clone(),
                Appearance::Dark => self.dark_theme_id.clone(),
            });
        }
        if let Some(raw_desktop) = &desktop_backup
            && let Some(parsed) = parse_profile_device_section(&Value::Object(raw_desktop.clone()))
            && let Some(glass) = parsed.values.get("glassOpacity").and_then(Value::as_f64)
        {
            effects.reduce_transparency = Some(glass >= 0.99);
        }
        self.persist_snapshot();
        Some((effects, app_backup, desktop_backup))
    }

    pub(crate) fn apply_fleet(&mut self, mut fleet: OrbitFleet) {
        let mut new_instance = false;
        for target in &fleet.instances {
            if self.sessions.sessions.contains_key(&target.server_id) {
                new_instance |= self
                    .sessions
                    .instance_server_ids
                    .insert(target.server_id.clone());
            }
        }
        if new_instance {
            self.persist_sessions();
        }
        for session in self.sessions.sessions.values().filter(|session| {
            !session.bearer.is_empty() && !self.sessions.is_instance(&session.server_id)
        }) {
            fleet.include_saved_node(&session.server_id, &session.label, &session.url);
        }
        self.fleet = fleet;
    }

    /// Applies a completed fetch from the Orbit Gateway and returns optional UI adopt effects.
    pub(crate) fn apply_fetch(
        &mut self,
        result: OrbitFetchResult,
        current_appearance: Appearance,
        allow_theme_adopt: bool,
    ) -> OrbitAdoptEffects {
        if self.active_profile_id() != result.node.profile.as_ref().map(|p| p.id) {
            self.binding_generation += 1;
        }
        self.node = Some(result.node.clone());
        self.profiles = result.profiles;
        self.apply_fleet(result.fleet);

        let Some(profile) = result.node.profile else {
            self.status = OrbitSyncStatus::Unbound {
                node_name: result.node.name,
                wireguard_ip: result.node.wireguard_ip,
            };
            // An unbound node keeps no profile panels, nor the grants they carried.
            let mut effects = OrbitAdoptEffects::default();
            if !self.profile_panels.is_empty()
                || !self.snapshot.panels.is_empty()
                || self.snapshot.panels_base.is_some()
            {
                self.profile_panels.clear();
                self.snapshot.panels.clear();
                self.snapshot.panels_base = None;
                self.snapshot.panels_meta = None;
                self.snapshot.panels_version = 0;
                self.persist_snapshot();
                effects.panels_changed = true;
            }
            return effects;
        };

        let mut effects = OrbitAdoptEffects::default();
        let same_profile = self.snapshot.profile_id == Some(profile.id);

        if !same_profile {
            self.snapshot.profile_version = 0;
            effects.panels_changed =
                self.snapshot.panels_base.take().is_some() || !self.profile_panels.is_empty();
            self.profile_panels.clear();
            self.snapshot.panels.clear();
            self.snapshot.panels_meta = None;
            self.snapshot.panels_version = 0;
        }
        if let Some(settings) = result.settings {
            if self.snapshot.prefs.sync_workspaces {
                self.workspaces = settings.workspaces.clone();
                self.snapshot.workspaces = settings.workspaces.clone();
            }

            if self.snapshot.prefs.sync_appearance
                && let Some(raw_app) = extract_section(&settings, APPEARANCE_SECTION)
            {
                let meta = settings
                    .sections
                    .as_ref()
                    .and_then(|s| s.get(APPEARANCE_SECTION))
                    .cloned();
                self.snapshot.appearance_version = meta.as_ref().map_or(0, |m| m.version);
                self.snapshot.appearance_meta = meta;
                self.snapshot.appearance_base = Some(raw_app.clone());
                if let Some(parsed) = parse_profile_appearance(&Value::Object(raw_app)) {
                    self.custom_themes = themes_from_profile_appearance(&parsed);
                    self.light_theme_id =
                        normalize_slot_theme_id(&parsed.themes.light, Appearance::Light);
                    self.dark_theme_id =
                        normalize_slot_theme_id(&parsed.themes.dark, Appearance::Dark);
                    if allow_theme_adopt {
                        let target_appearance = match parsed.mode {
                            ProfileAppearanceMode::Light => Appearance::Light,
                            ProfileAppearanceMode::Dark => Appearance::Dark,
                            ProfileAppearanceMode::System => current_appearance,
                        };
                        effects.follow_system =
                            matches!(parsed.mode, ProfileAppearanceMode::System);
                        let slot_id = match target_appearance {
                            Appearance::Light => self.light_theme_id.clone(),
                            Appearance::Dark => self.dark_theme_id.clone(),
                        };
                        effects.theme_id = Some(slot_id);
                    }
                }
            }

            if self.snapshot.prefs.sync_desktop_settings
                && let Some(raw_desktop) = extract_section(&settings, DESKTOP_DEVICE_SECTION)
            {
                let meta = settings
                    .sections
                    .as_ref()
                    .and_then(|s| s.get(DESKTOP_DEVICE_SECTION))
                    .cloned();
                self.snapshot.desktop_version = meta.as_ref().map_or(0, |m| m.version);
                self.snapshot.desktop_meta = meta;
                self.snapshot.desktop_base = Some(raw_desktop.clone());
                if let Some(parsed) = parse_profile_device_section(&Value::Object(raw_desktop))
                    && let Some(glass) = parsed.values.get("glassOpacity").and_then(Value::as_f64)
                {
                    effects.reduce_transparency = Some(glass >= 0.99);
                }
            }

            effects.panels_changed |= self.adopt_profile_panels(&settings).unwrap_or(false);
            self.snapshot.profile_version = if same_profile {
                self.snapshot.profile_version.max(settings.version)
            } else {
                settings.version
            };
        }

        self.snapshot.profile_id = Some(profile.id);
        self.status = OrbitSyncStatus::Synced {
            node_name: result.node.name,
            wireguard_ip: result.node.wireguard_ip,
            profile_name: profile.name,
            profile_version: self.snapshot.profile_version,
            workspace_count: self.workspaces.len(),
            custom_theme_count: self.custom_themes.len(),
        };
        self.persist_snapshot();
        effects
    }

    /// Update the raw section, its version, and the web descriptors as one snapshot.
    fn adopt_profile_panels(&mut self, settings: &OrbitProfileSettings) -> Result<bool, String> {
        let raw = extract_section(settings, PANELS_SECTION);
        if raw.is_none() && settings.sections.is_none() {
            return Ok(false);
        }
        let meta = settings
            .sections
            .as_ref()
            .and_then(|s| s.get(PANELS_SECTION))
            .cloned();
        let version = meta.as_ref().map_or(0, |m| m.version);
        // A refresh can finish after a confirmed write. Versions are comparable only
        // within the same profile; a newly bound profile may start at a lower version.
        if self.snapshot.profile_id == Some(settings.profile_id) {
            let fresh = match (&meta, &self.snapshot.panels_meta) {
                (Some(next), Some(current)) => next.version > current.version,
                // Missing sections and legacy responses only carry a profile version.
                _ => settings.version >= self.snapshot.profile_version,
            };
            if !fresh {
                return Ok(false);
            }
        }
        let section = settings.profile_panels().map_err(|err| err.to_string())?;
        let panels = section
            .as_ref()
            .map(|s| s.orbit_descriptors())
            .unwrap_or_default();
        let changed = self.profile_panels != panels || self.snapshot.panels_base != raw;
        self.snapshot.panels_version = version;
        self.snapshot.panels_meta = meta;
        self.snapshot.panels_base = raw;
        self.snapshot.panels.clone_from(&panels);
        self.profile_panels = panels;
        Ok(changed)
    }

    pub(crate) fn apply_saved_panel_edit(
        &mut self,
        generation: u64,
        saved: &OrbitProfileSettings,
    ) -> Result<(), String> {
        if self.binding_generation != generation
            || self.active_profile_id() != Some(saved.profile_id)
        {
            return Err("The bound Orbit profile changed.".to_owned());
        }
        saved
            .sections
            .as_ref()
            .and_then(|s| s.get(PANELS_SECTION))
            .ok_or("Missing saved panels version.")?;
        self.adopt_profile_panels(saved)?;
        self.snapshot.profile_version = self.snapshot.profile_version.max(saved.version);
        self.persist_snapshot();
        Ok(())
    }

    /// Builds an `appearance` section JSON document reflecting a user theme switch.
    #[must_use]
    pub(crate) fn build_appearance_document(
        &mut self,
        theme: &ThemeDefinition,
    ) -> Map<String, Value> {
        let mode = match theme.appearance {
            Appearance::Light => {
                self.light_theme_id = theme.id.clone();
                ProfileAppearanceMode::Light
            }
            Appearance::Dark => {
                self.dark_theme_id = theme.id.clone();
                ProfileAppearanceMode::Dark
            }
        };

        let mut base = self.snapshot.appearance_base.clone().unwrap_or_else(|| {
            let mut m = Map::new();
            m.insert("schema".into(), json!(PROFILE_SCHEMA_VERSION));
            m.insert("contrast".into(), json!(50));
            m.insert("customThemes".into(), json!([]));
            m
        });

        base.insert("schema".into(), json!(PROFILE_SCHEMA_VERSION));
        base.insert(
            "mode".into(),
            serde_json::to_value(mode).unwrap_or(json!("dark")),
        );
        if !base.contains_key("contrast") {
            base.insert("contrast".into(), json!(50));
        }
        if !base.contains_key("customThemes") {
            base.insert("customThemes".into(), json!([]));
        }

        let light_slot =
            theme_slot_for_id(&self.light_theme_id, Appearance::Light, &self.custom_themes);
        let dark_slot =
            theme_slot_for_id(&self.dark_theme_id, Appearance::Dark, &self.custom_themes);
        base.insert(
            "themes".into(),
            json!({
                "light": light_slot,
                "dark": dark_slot,
            }),
        );
        base
    }

    /// Builds a `devices.desktop` section document reflecting `reduce_transparency`.
    #[must_use]
    pub(crate) fn build_desktop_settings_document(
        &self,
        reduce_transparency: bool,
    ) -> Map<String, Value> {
        let mut section = self.snapshot.desktop_base.clone().unwrap_or_else(|| {
            let mut m = Map::new();
            m.insert("schema".into(), json!(PROFILE_SCHEMA_VERSION));
            m.insert("values".into(), json!({}));
            m
        });
        section.insert("schema".into(), json!(PROFILE_SCHEMA_VERSION));
        let values = section
            .entry("values".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(obj) = values.as_object_mut() {
            obj.insert(
                "glassOpacity".to_owned(),
                json!(if reduce_transparency { 1.0 } else { 0.72 }),
            );
        }
        section
    }
}

/// Optional UI mutations triggered when adopting a remote Orbit profile snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct OrbitAdoptEffects {
    pub(crate) theme_id: Option<String>,
    /// The profile's appearance mode is System: `theme_id` is the slot for the macOS appearance.
    pub(crate) follow_system: bool,
    pub(crate) reduce_transparency: Option<bool>,
    /// True when the profile's synced `panels` section changed and add-ons should reload.
    pub(crate) panels_changed: bool,
}

/// Returns true unless `CONN_GPUI_ORBIT_SYNC=0` explicitly opts out, or the app is running
/// under `CONN_GPUI_AUTOMATION` (where live profile sync defaults off unless explicitly opted in).
#[must_use]
pub(crate) fn orbit_sync_enabled_by_env() -> bool {
    if cfg!(test) {
        return false;
    }
    if let Ok(val) = std::env::var("CONN_GPUI_ORBIT_SYNC") {
        return !matches!(val.trim(), "0" | "false" | "off" | "no");
    }
    std::env::var_os("CONN_GPUI_AUTOMATION").is_none()
}

/// Returns true when the user did NOT pin an explicit theme via `CONN_GPUI_THEME` /
/// `CONN_GPUI_THEME_FILE`.
#[must_use]
pub(crate) fn allow_startup_theme_adopt() -> bool {
    std::env::var_os("CONN_GPUI_THEME").is_none()
        && std::env::var_os("CONN_GPUI_THEME_FILE").is_none()
}

/// Converts custom and resolved slot themes from a parsed [`ProfileAppearance`] into usable
/// [`ThemeDefinition`]s.
#[must_use]
pub(crate) fn themes_from_profile_appearance(
    appearance: &ProfileAppearance,
) -> Vec<ThemeDefinition> {
    let mut out: Vec<ThemeDefinition> = Vec::new();
    let mut push_unique = |def: ThemeDefinition| {
        if conn_theme::theme_by_id(&def.id).is_some() {
            return;
        }
        if let Some(existing) = out.iter_mut().find(|t| t.id == def.id) {
            *existing = def;
        } else {
            out.push(def);
        }
    };

    for custom in &appearance.custom_themes {
        let app = to_conn_appearance(custom.appearance);
        push_unique(theme_from_role_colors(
            custom.id.clone(),
            custom.name.clone(),
            app,
            &custom.colors,
        ));
    }

    for slot in [&appearance.themes.light, &appearance.themes.dark] {
        if let ProfileThemeSlot::Resolved {
            id,
            name,
            appearance: slot_app,
            colors,
            ..
        } = slot
        {
            push_unique(theme_from_role_colors(
                id.clone(),
                name.clone(),
                to_conn_appearance(*slot_app),
                colors,
            ));
        }
    }

    out
}

fn format_section_change(label: &str, meta: Option<&SectionMeta>) -> Option<String> {
    let meta = meta?;
    if meta.version <= 0 {
        return None;
    }
    let by = meta
        .updated_by
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|who| format!(" by {who}"))
        .unwrap_or_default();
    let when = meta
        .updated_at
        .as_deref()
        .and_then(|ts| ts.get(..16))
        .map(|ts| format!(" ({})", ts.replace('T', " ")))
        .unwrap_or_default();
    Some(format!("{label}: v{}{by}{when}", meta.version))
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn to_conn_appearance(app: ProfileThemeAppearance) -> Appearance {
    match app {
        ProfileThemeAppearance::Light => Appearance::Light,
        ProfileThemeAppearance::Dark => Appearance::Dark,
    }
}

fn to_profile_appearance(app: Appearance) -> ProfileThemeAppearance {
    match app {
        Appearance::Light => ProfileThemeAppearance::Light,
        Appearance::Dark => ProfileThemeAppearance::Dark,
    }
}

fn normalize_slot_theme_id(slot: &ProfileThemeSlot, appearance: Appearance) -> String {
    match slot {
        ProfileThemeSlot::Reference {
            source: ThemeSlotSource::Stock,
            ..
        } => match appearance {
            Appearance::Light => "t3-code-light".to_owned(),
            Appearance::Dark => "t3-code-dark".to_owned(),
        },
        other => {
            let id = other.id();
            if id == "t3-code" {
                match appearance {
                    Appearance::Light => "t3-code-light".to_owned(),
                    Appearance::Dark => "t3-code-dark".to_owned(),
                }
            } else {
                id.to_owned()
            }
        }
    }
}

fn theme_slot_for_id(
    theme_id: &str,
    appearance: Appearance,
    custom_themes: &[ThemeDefinition],
) -> ProfileThemeSlot {
    if theme_id == "t3-code-light" || theme_id == "t3-code-dark" || theme_id == "t3-code" {
        return ProfileThemeSlot::stock();
    }
    if conn_theme::theme_by_id(theme_id).is_some() {
        return ProfileThemeSlot::builtin(theme_id);
    }
    if let Some(custom) = custom_themes.iter().find(|t| t.id == theme_id) {
        let colors: BTreeMap<String, String> = custom
            .roles
            .iter()
            .map(|(k, rgba)| (k.clone(), rgba_to_hex(*rgba)))
            .collect();
        return ProfileThemeSlot::Resolved {
            id: custom.id.clone(),
            name: custom.name.clone(),
            source: ThemeSlotSource::Custom,
            appearance: to_profile_appearance(appearance),
            colors,
        };
    }
    ProfileThemeSlot::stock()
}

fn rgba_to_hex(rgba: Rgba) -> String {
    let r = (rgba.r.clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = (rgba.g.clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = (rgba.b.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// The scope `client`'s answer naming `node` confirmed, confirmed in `reader`'s cache before its
/// read starts,
/// so that read records its answer for that scope.
async fn confirm_and_read(
    client: &OrbitProfileClient,
    node: &OrbitNode,
    reader: Option<ProjectSyncReader>,
) -> (Option<ConfirmedHubAccount>, Option<ProjectSyncRead>) {
    let confirmed = ConfirmedHubAccount::of_answer(client, node);
    let Some(reader) = reader else {
        return (confirmed, None);
    };
    if let Some(who) = &confirmed {
        reader.confirm(who);
    }
    (confirmed, Some(reader.read().await))
}

/// Fetches `/me`, `/profiles`, `/profiles/{id}/settings`, the Orbit Nodes & Instances fleet and,
/// with a reader, the Hub's `project-sync` snapshot.
pub(crate) async fn fetch_orbit_profile(
    project_sync: Option<ProjectSyncReader>,
) -> Result<OrbitFetchResult, ProfileError> {
    let client =
        OrbitProfileClient::live().map_err(|err| ProfileError::Unreachable(err.to_string()))?;
    let fleet_client =
        OrbitFleetClient::live().map_err(|err| ProfileError::Unreachable(err.to_string()))?;
    let node = client.me().await?;
    let profiles = client.profiles().await.unwrap_or_default();
    let settings = match &node.profile {
        Some(profile) => Some(client.settings(profile.id).await?),
        None => None,
    };
    let fleet = fleet_client
        .list_fleet(Some(&node.name))
        .await
        .unwrap_or_default();
    let (confirmed, project_sync) = confirm_and_read(&client, &node, project_sync).await;
    Ok(OrbitFetchResult {
        node,
        profiles,
        settings,
        fleet,
        confirmed,
        project_sync,
    })
}

/// Binds this Orbit Node to `profile_id` and immediately fetches the bound profile + fleet.
pub(crate) async fn bind_and_fetch_orbit_profile(
    profile_id: i64,
    project_sync: Option<ProjectSyncReader>,
) -> Result<OrbitFetchResult, ProfileError> {
    let client =
        OrbitProfileClient::live().map_err(|err| ProfileError::Unreachable(err.to_string()))?;
    let fleet_client =
        OrbitFleetClient::live().map_err(|err| ProfileError::Unreachable(err.to_string()))?;
    let node = client.bind_profile(profile_id).await?;
    let profiles = client.profiles().await.unwrap_or_default();
    let settings = match &node.profile {
        Some(profile) => Some(client.settings(profile.id).await?),
        None => None,
    };
    let fleet = fleet_client
        .list_fleet(Some(&node.name))
        .await
        .unwrap_or_default();
    let (confirmed, project_sync) = confirm_and_read(&client, &node, project_sync).await;
    Ok(OrbitFetchResult {
        node,
        profiles,
        settings,
        fleet,
        confirmed,
        project_sync,
    })
}

/// Creates a new Orbit profile (`POST /profiles`), binds this Node to it, and fetches state.
pub(crate) async fn create_and_bind_orbit_profile(
    name: String,
    project_sync: Option<ProjectSyncReader>,
) -> Result<OrbitFetchResult, ProfileError> {
    let client =
        OrbitProfileClient::live().map_err(|err| ProfileError::Unreachable(err.to_string()))?;
    let created = client.create_profile(name.trim()).await?;
    bind_and_fetch_orbit_profile(created.id, project_sync).await
}

/// Pushes an updated `appearance` section to Orbit Gateway with 3-way conflict merge.
pub(crate) async fn push_appearance_section(
    profile_id: i64,
    base: Option<Map<String, Value>>,
    local: Map<String, Value>,
    version: i64,
) -> Result<OrbitProfileSettings, ProfileError> {
    let client =
        OrbitProfileClient::live().map_err(|err| ProfileError::Unreachable(err.to_string()))?;
    client
        .push_section_merged(
            profile_id,
            APPEARANCE_SECTION,
            base.as_ref(),
            &local,
            version,
            merge_appearance,
        )
        .await
}

/// Pushes an updated `devices.desktop` section to Orbit Gateway with 3-way conflict merge.
pub(crate) async fn push_desktop_section(
    profile_id: i64,
    base: Option<Map<String, Value>>,
    local: Map<String, Value>,
    version: i64,
) -> Result<OrbitProfileSettings, ProfileError> {
    let client =
        OrbitProfileClient::live().map_err(|err| ProfileError::Unreachable(err.to_string()))?;
    client
        .push_section_merged(
            profile_id,
            DESKTOP_DEVICE_SECTION,
            base.as_ref(),
            &local,
            version,
            merge_device_section,
        )
        .await
}

/// Force-pushes the local `appearance` and/or `devices.desktop` sections to replace the profile's
/// values ("Use this device" / "Restore previous settings").
pub(crate) async fn force_push_profile_sections(
    profile_id: i64,
    appearance: Option<Map<String, Value>>,
    desktop: Option<Map<String, Value>>,
) -> Result<OrbitProfileSettings, ProfileError> {
    let client =
        OrbitProfileClient::live().map_err(|err| ProfileError::Unreachable(err.to_string()))?;
    let latest = client.settings(profile_id).await?;
    let mut patches = BTreeMap::new();
    if let Some(app_doc) = appearance {
        let ver = latest
            .sections
            .as_ref()
            .and_then(|s| s.get(APPEARANCE_SECTION))
            .map_or(0, |m| m.version);
        patches.insert(
            APPEARANCE_SECTION.to_owned(),
            SectionPatch {
                version: ver,
                value: Some(to_gateway_form(&app_doc)),
            },
        );
    }
    if let Some(desk_doc) = desktop {
        let ver = latest
            .sections
            .as_ref()
            .and_then(|s| s.get(DESKTOP_DEVICE_SECTION))
            .map_or(0, |m| m.version);
        patches.insert(
            DESKTOP_DEVICE_SECTION.to_owned(),
            SectionPatch {
                version: ver,
                value: Some(to_gateway_form(&desk_doc)),
            },
        );
    }
    if patches.is_empty() {
        return Ok(latest);
    }
    client.patch_sections(profile_id, &patches).await
}

/// The connection plan for an Orbit Node or Instance, once the Hub confirms its held session.
///
/// This is the shared rule in `conn-orbit` ([`OrbitFleetClient::resolve_environment_connect`]):
/// every Orbit connection the app opens (a chosen target, a restored primary, a linked
/// environment) starts from this plan, never from a saved bearer.
pub(crate) async fn orbit_confirmed_connect(
    server_id: String,
) -> Result<conn_desktop::orbit::EnvironmentConnectPlan, ProfileError> {
    #[cfg(test)]
    if let Some(transport) = held_session_gateway::scripted(&server_id) {
        return OrbitFleetClient::new(transport)
            .resolve_environment_connect(&server_id)
            .await;
    }
    let client =
        OrbitFleetClient::live().map_err(|err| ProfileError::Unreachable(err.to_string()))?;
    client.resolve_environment_connect(&server_id).await
}

/// Resolves a task-agent or saved thread link against Hub before anything wakes an Instance or
/// contacts its Station: the shared [`conn_desktop::orbit::AgentLinkResolver`], which sends only
/// passive `GET`s. A Gateway this app cannot build fails closed as unreachable.
pub(crate) async fn resolve_agent_link(
    target: conn_desktop::orbit::AgentLinkTarget,
) -> conn_desktop::orbit::agent_links::AgentLinkResult {
    use conn_desktop::orbit::agent_links::AgentLinkErrorReason;
    use conn_desktop::orbit::{AgentLinkError, AgentLinkResolver, GatewayTransport};

    let unreachable = || AgentLinkError {
        reason: AgentLinkErrorReason::Unreachable,
        message: "The Orbit Gateway did not answer.".to_owned(),
    };
    #[cfg(test)]
    let transport: Arc<dyn GatewayTransport> =
        agent_link_gateway::scripted(&target.environment_id).ok_or_else(unreachable)?;
    #[cfg(not(test))]
    let transport: Arc<dyn GatewayTransport> =
        Arc::new(conn_desktop::orbit::OrbitGateway::new().map_err(|_| unreachable())?);
    AgentLinkResolver::new(transport).resolve(&target).await
}

/// Test seam: a scripted Hub for the agent link resolver, keyed by the link's environment. With
/// no script the resolver fails closed as unreachable, so no test reaches the live Gateway.
#[cfg(test)]
pub(crate) mod agent_link_gateway {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, PoisonError};

    use conn_desktop::orbit::GatewayTransport;

    type Scripts = Mutex<HashMap<String, Arc<dyn GatewayTransport>>>;

    static SCRIPTS: std::sync::LazyLock<Scripts> = std::sync::LazyLock::new(Scripts::default);

    pub(crate) fn install(environment_id: &str, transport: Arc<dyn GatewayTransport>) {
        SCRIPTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(environment_id.to_owned(), transport);
    }

    pub(crate) fn clear(environment_id: &str) {
        SCRIPTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(environment_id);
    }

    pub(super) fn scripted(environment_id: &str) -> Option<Arc<dyn GatewayTransport>> {
        SCRIPTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(environment_id)
            .cloned()
    }

    /// What the scripted Hub says about the link's task.
    #[derive(Clone, Debug)]
    pub(crate) enum HubAnswer {
        /// Task `task` is running on an awake, ready Instance whose Station is usable, and its
        /// agent ran `thread` on `environment`.
        Live,
        /// The task's Instance is asleep; the agent's attempt kept history `status`.
        Asleep { status: &'static str },
        /// The task's Instance is removed; the agent's attempt kept history `status`.
        Gone { status: &'static str },
        /// The task ended and `task:archive` removed its history.
        Archived,
        /// Hub refuses this device (`403 node_access.required`).
        Refused,
        /// Hub has no such task (`404 not_found` on the task itself).
        Deleted,
        /// The Gateway does not answer.
        Unreachable,
        /// Hub lists the Instance but no task holds it: a bare link is no task agent's.
        NoTask,
    }

    /// A scripted Hub for one task-agent link. It answers only the passive reads the resolver
    /// sends (task, agents, history, and the fleet and task lists for a bare link) and records
    /// every request, so a test can prove nothing woke the Instance or asked a Station.
    pub(crate) struct AgentHub {
        pub(crate) task_id: i64,
        pub(crate) instance_id: i64,
        pub(crate) environment: String,
        pub(crate) thread: String,
        pub(crate) answer: HubAnswer,
        seen: Mutex<Vec<(conn_desktop::orbit::gateway::GatewayMethod, String)>>,
    }

    impl AgentHub {
        pub(crate) fn install(
            task_id: i64,
            environment: &str,
            thread: &str,
            answer: HubAnswer,
        ) -> Arc<Self> {
            let hub = Arc::new(Self {
                task_id,
                instance_id: 9000 + task_id,
                environment: environment.to_owned(),
                thread: thread.to_owned(),
                answer,
                seen: Mutex::new(Vec::new()),
            });
            install(environment, Arc::clone(&hub) as Arc<dyn GatewayTransport>);
            hub
        }

        /// Every request so far, as `(method, path)`.
        pub(crate) fn seen(&self) -> Vec<(conn_desktop::orbit::gateway::GatewayMethod, String)> {
            self.seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }

        /// Hub was asked, and only with passive reads: no wake, no session, no write.
        pub(crate) fn assert_passive(&self) {
            let seen = self.seen();
            assert!(!seen.is_empty(), "Hub was asked first");
            for (method, path) in &seen {
                assert_eq!(
                    *method,
                    conn_desktop::orbit::gateway::GatewayMethod::Get,
                    "{seen:?}"
                );
                assert!(!path.contains("wake"), "{seen:?}");
                assert!(!path.contains("session"), "{seen:?}");
                assert!(!path.starts_with("/environments"), "{seen:?}");
            }
        }

        fn hub_state(&self) -> serde_json::Value {
            match self.answer {
                HubAnswer::Live => serde_json::json!({
                    "power": "awake", "setup": "ready", "station": "usable", "available_actions": []
                }),
                HubAnswer::Gone { .. } | HubAnswer::Archived => serde_json::json!({
                    "power": "unknown", "setup": "unknown", "station": "unavailable",
                    "instance_state": "missing"
                }),
                _ => serde_json::json!({
                    "power": "asleep", "setup": "ready", "station": "unavailable"
                }),
            }
        }

        fn conn(&self, thread: &str) -> serde_json::Value {
            serde_json::json!({
                "environment_id": self.environment,
                "thread_id": thread,
                "link": format!("conn://thread/{}/{thread}", self.environment),
            })
        }

        fn answer(&self, path: &str) -> (u16, serde_json::Value) {
            use serde_json::json;
            let task = self.task_id;
            let ended = matches!(self.answer, HubAnswer::Gone { .. } | HubAnswer::Archived);
            let archived = matches!(self.answer, HubAnswer::Archived);
            let not_found = (
                404,
                json!({ "error": { "code": "not_found", "message": "Task not found." } }),
            );
            let list = |data: serde_json::Value| {
                (
                    200,
                    json!({ "data": data, "meta": { "next_cursor": null } }),
                )
            };
            if path == format!("/tasks/{task}") {
                if matches!(self.answer, HubAnswer::Deleted) {
                    return not_found;
                }
                return (
                    200,
                    json!({ "data": {
                        "id": task, "parent_id": null, "title": "Agent link task",
                        "status": if ended { "completed" } else { "running" },
                        // An ended task's binding is removed.
                        "instance_id": if ended { json!(null) } else { json!(self.instance_id) },
                        "project": { "id": 7, "slug": "orbit", "name": "Orbit" },
                        "brief": "b", "subtasks": [],
                        "hub": self.hub_state(),
                        "archived_at": if archived { json!("2026-12-19T12:00:00Z") } else { json!(null) },
                        "created_at": "2026-12-19T10:00:00Z",
                        "updated_at": "2026-12-19T10:00:00Z",
                    }}),
                );
            }
            if path == format!("/tasks/{task}/agents") {
                return (
                    200,
                    json!({ "data": [{
                        "id": 51, "role": "implementer", "scope": "task", "subtask_id": null,
                        "state": if ended { "done" } else { "working" },
                        "conn": self.conn(&self.thread),
                        "conversations": [{ "conn": self.conn(&self.thread) }],
                    }]}),
                );
            }
            if path == format!("/tasks/{task}/history") {
                let status = match self.answer {
                    HubAnswer::Asleep { status } | HubAnswer::Gone { status } => status,
                    _ => "complete",
                };
                return (
                    200,
                    json!({
                        "data": {
                            "task_id": task,
                            "archived_at": if archived { json!("2026-12-19T12:00:00Z") } else { json!(null) },
                            "attempts": [{
                                "id": 1, "agent_id": 51, "role": "implementer", "subtask_id": null,
                                "conn": self.conn(&self.thread),
                                "history": {
                                    "status": status,
                                    "reason": (status == "incomplete").then_some("truncated"),
                                },
                                "children": [],
                            }],
                        },
                        "meta": { "next_cursor": null },
                    }),
                );
            }
            match path {
                "/nodes" => list(json!([])),
                "/projects" => list(json!([{ "id": 7, "name": "Orbit", "slug": "orbit" }])),
                "/instances" => list(json!([{
                    "id": self.instance_id, "project_id": 7, "project": "orbit",
                    "node": "beast", "name": format!("task-{task}"), "status": "active",
                    "power": if matches!(self.answer, HubAnswer::Live) { "awake" } else { "asleep" },
                    "conn": { "environment_id": self.environment, "url": "http://10.44.0.7:3800" },
                }])),
                "/tasks" if matches!(self.answer, HubAnswer::NoTask) => list(json!([])),
                "/tasks" => list(json!([{
                    "id": task, "title": "Agent link task",
                    "status": if ended { "completed" } else { "running" },
                    "instance_id": self.instance_id,
                    "project": { "id": 7, "slug": "orbit", "name": "Orbit" },
                }])),
                _ => (
                    404,
                    json!({ "error": { "code": "http.404", "message": "no route" } }),
                ),
            }
        }
    }

    impl GatewayTransport for AgentHub {
        fn send(
            &self,
            request: conn_desktop::orbit::GatewayRequest,
        ) -> conn_desktop::orbit::gateway::BoxFuture<
            '_,
            Result<conn_desktop::orbit::GatewayResponse, conn_desktop::orbit::GatewayError>,
        > {
            self.seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((request.method, request.path.clone()));
            let outcome = match self.answer {
                HubAnswer::Unreachable => Err(conn_desktop::orbit::GatewayError::Network(
                    "down".to_owned(),
                )),
                HubAnswer::Refused => Ok((
                    403,
                    serde_json::json!({ "error": {
                        "code": "node_access.required",
                        "message": "This Node has no access edge."
                    }}),
                )),
                _ => Ok(self.answer(&request.path)),
            };
            Box::pin(async move {
                outcome.map(|(status, body)| conn_desktop::orbit::GatewayResponse {
                    status,
                    body: body.to_string(),
                })
            })
        }
    }

    /// Removes an [`AgentHub`] script when the test ends.
    pub(crate) struct AgentHubGuard(pub(crate) String);

    impl Drop for AgentHubGuard {
        fn drop(&mut self) {
            clear(&self.0);
        }
    }
}

/// Test seam: a scripted Gateway for one environment's held-session read. The app's entry points
/// still go through [`orbit_confirmed_connect`] and the shared
/// [`OrbitFleetClient::resolve_environment_connect`]; only the transport under them is replaced. Keyed by environment, so parallel tests that use
/// distinct ids never share a script.
#[cfg(test)]
pub(crate) mod held_session_gateway {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, PoisonError};

    use conn_desktop::orbit::GatewayTransport;

    type Scripts = Mutex<HashMap<String, Arc<dyn GatewayTransport>>>;

    static SCRIPTS: std::sync::LazyLock<Scripts> = std::sync::LazyLock::new(Scripts::default);

    /// Routes `environment_id`'s held-session reads to `transport` until [`clear`].
    pub(crate) fn install(environment_id: &str, transport: Arc<dyn GatewayTransport>) {
        SCRIPTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(environment_id.to_owned(), transport);
    }

    pub(crate) fn clear(environment_id: &str) {
        SCRIPTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(environment_id);
    }

    pub(super) fn scripted(environment_id: &str) -> Option<Arc<dyn GatewayTransport>> {
        SCRIPTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(environment_id)
            .cloned()
    }

    pub(crate) fn has_script(environment_id: &str) -> bool {
        SCRIPTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(environment_id)
    }
}

/// Refreshes only the Orbit Nodes & Instances fleet from `gateway.orbit` (called on Orbit NATS
/// `FleetChanged` notices so waking/stopping Instances updates live without polling).
pub(crate) async fn fetch_orbit_fleet(
    local_node_name: Option<String>,
) -> Result<OrbitFleet, ProfileError> {
    let client =
        OrbitFleetClient::live().map_err(|err| ProfileError::Unreachable(err.to_string()))?;
    client.list_fleet(local_node_name.as_deref()).await
}

/// Requests Orbit to wake a stopped Instance (`POST /api/v1/instances/{id}/wake`).
pub(crate) async fn wake_orbit_instance(instance_id: i64) -> Result<(), ProfileError> {
    let client =
        OrbitFleetClient::live().map_err(|err| ProfileError::Unreachable(err.to_string()))?;
    client.wake_and_wait_instance(instance_id).await
}

/// Persists a panel's active `previewUrl` route override (or clears it with `None`) in the bound
/// Orbit profile's `panels` section via `PATCH /api/v1/conn/profiles/{id}/settings`.
pub(crate) async fn push_panel_preview_url(
    profile_id: i64,
    panel_id: String,
    preview_url: Option<String>,
) -> Result<Option<OrbitProfileSettings>, ProfileError> {
    let client =
        OrbitProfileClient::live().map_err(|err| ProfileError::Unreachable(err.to_string()))?;
    client
        .set_panel_preview_url(profile_id, &panel_id, preview_url)
        .await
}

/// Fetches active routed Orbit Instances belonging to `project_slug` (`GET /api/v1/instances`).
pub(crate) async fn fetch_orbit_project_instances(
    project_slug: String,
) -> Result<Vec<OrbitInstanceRoute>, ProfileError> {
    let client =
        OrbitProjectsClient::live().map_err(|err| ProfileError::Unreachable(err.to_string()))?;
    client.list_project_instances(&project_slug).await
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use crate::app::project_sync_tests::ScriptedHub;
    use conn_desktop::orbit::GatewayResponse;

    fn body(filings: &[(&str, i64)], icon: &Value) -> Value {
        json!({"data": {
            "environments": ["env"],
            "projects": [{"id": 7, "slug": "acme", "name": "Acme",
                "icon": icon, "icon_revision": if icon.is_null() { 0 } else { 2 }}],
            "filings": filings.iter().map(|(thread, project)| json!({
                "environment_id": "env", "thread_id": thread, "project_id": project,
                "updated_at": "x"})).collect::<Vec<_>>(),
            "limits": {"projects": 10, "filings": 10},
        }})
    }

    fn rocket() -> Value {
        json!({"kind": "emoji", "emoji": "🚀"})
    }

    fn who(hub: &str, account: &str) -> ConfirmedHubAccount {
        who_on_node(hub, account, 0)
    }

    fn who_on_node(hub: &str, account: &str, node_id: i64) -> ConfirmedHubAccount {
        let node = OrbitNode {
            id: node_id,
            name: account.to_owned(),
            wireguard_ip: String::new(),
            profile: None,
            profile_channel: None,
        };
        ConfirmedHubAccount::of(hub, &node).expect("confirmed")
    }

    fn sync_with(hub: &Arc<ScriptedHub>, cache: ProjectIdentityCache) -> HubProjectSync {
        let mut sync = HubProjectSync::default();
        sync.install_with_cache(Arc::clone(hub) as _, cache);
        sync
    }

    fn run(sync: &mut HubProjectSync) -> ProjectSyncApplied {
        let reader = sync.reader().expect("reader");
        sync.apply(futures::executor::block_on(reader.read()))
    }

    fn shown(applied: ProjectSyncApplied) -> Arc<HubFilings> {
        match applied {
            ProjectSyncApplied::Shown(filings) => filings,
            other => panic!("expected a shown snapshot, got {other:?}"),
        }
    }

    fn refused(status: u16) -> Result<GatewayResponse, conn_desktop::orbit::GatewayError> {
        Ok(GatewayResponse {
            status,
            body: json!({"error": {"code": "forbidden", "message": "no"}}).to_string(),
        })
    }

    /// A confirmed live read persisted under one Hub and account, then a fresh process.
    fn seeded(dir: &std::path::Path, account: &str, filings: &[(&str, i64)]) {
        let hub = Arc::new(ScriptedHub::default());
        hub.push_json(&body(filings, &rocket()));
        let mut sync = sync_with(&hub, ProjectIdentityCache::new(dir));
        assert!(matches!(
            sync.confirm(&who("https://hub.a", account)),
            ProjectSyncApplied::Kept
        ));
        shown(run(&mut sync));
    }

    #[test]
    fn orbit_filing_sync_keeps_the_last_snapshot_and_drops_a_replaced_identitys_answers() {
        let hub = Arc::new(ScriptedHub::default());
        let mut sync = sync_with(&hub, ProjectIdentityCache::memory_only());
        assert!(!sync.set_identity(1), "the first Node is no replacement");
        hub.push_json(&body(&[("t1", 7)], &rocket()));
        let applied = shown(run(&mut sync));
        assert_eq!(
            applied.filing_of("env", "t1"),
            conn_state::HubFiling::Filed(7)
        );
        assert!(!applied.is_cached());
        assert_eq!(
            applied.project(7).and_then(|p| p.icon.clone()),
            Some(HubProjectIcon::Emoji("🚀".to_owned()))
        );
        // A transient failure keeps the snapshot.
        hub.push(Err(conn_desktop::orbit::GatewayError::Network(
            "down".to_owned(),
        )));
        assert!(matches!(run(&mut sync), ProjectSyncApplied::Kept));
        assert!(sync.filings().is_some());
        // A new identity drops it, and an answer started before is ignored.
        let stale = sync.reader().expect("reader");
        assert!(sync.set_identity(2));
        assert!(sync.filings().is_none());
        hub.push_json(&body(&[("t1", 7)], &rocket()));
        assert!(
            matches!(
                sync.apply(futures::executor::block_on(stale.read())),
                ProjectSyncApplied::Kept
            ),
            "stale generation"
        );
        hub.push_json(&body(&[], &Value::Null));
        let fresh = shown(run(&mut sync));
        assert_eq!(fresh.filing_of("env", "t1"), conn_state::HubFiling::Unfiled);
        assert_eq!(
            fresh.filing_of("other", "t1"),
            conn_state::HubFiling::Unknown
        );
    }

    #[test]
    fn orbit_filing_cold_start_hydrates_the_confirmed_scope_then_live_replaces_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        seeded(dir.path(), "nick", &[("t1", 7)]);

        // A cold start shows nothing until the Hub confirms the Hub and account.
        let hub = Arc::new(ScriptedHub::default());
        let mut sync = sync_with(&hub, ProjectIdentityCache::new(dir.path()));
        assert!(sync.filings().is_none());
        let cached = shown(sync.confirm(&who("https://hub.a", "nick")));
        assert!(cached.is_cached(), "cached provenance");
        assert_eq!(
            cached.filing_of("env", "t1"),
            conn_state::HubFiling::Filed(7)
        );
        // Confirming the same scope again changes nothing.
        assert!(matches!(
            sync.confirm(&who("https://hub.a", "nick")),
            ProjectSyncApplied::Kept
        ));

        // A transient failure keeps the cached identity.
        hub.push(Err(conn_desktop::orbit::GatewayError::Network(
            "down".to_owned(),
        )));
        assert!(matches!(run(&mut sync), ProjectSyncApplied::Kept));
        assert!(sync.filings().is_some_and(|f| f.is_cached()));

        // The live read replaces it, even with nothing changed, and records it.
        hub.push_json(&body(&[("t1", 7)], &rocket()));
        let live = shown(run(&mut sync));
        assert!(!live.is_cached(), "live provenance");
        assert!(
            sync.last_changes()
                .is_some_and(ProjectSyncChanges::is_empty)
        );

        // The icon cleared on the Hub: the live snapshot clears it and the cache keeps that.
        hub.push_json(&body(&[("t1", 7)], &Value::Null));
        let cleared = shown(run(&mut sync));
        assert_eq!(cleared.project(7).and_then(|p| p.icon.clone()), None);
        let reopened = sync_with(
            &Arc::new(ScriptedHub::default()),
            ProjectIdentityCache::new(dir.path()),
        );
        let mut reopened = reopened;
        let again = shown(reopened.confirm(&who("https://hub.a", "nick")));
        assert_eq!(
            again.project(7).and_then(|p| p.icon.clone()),
            None,
            "icon cleared on disk"
        );
        assert_eq!(
            reopened
                .reader
                .as_ref()
                .and_then(|r| r.with_cache(|c| c.active()))
                .map(|a| a.origin),
            Some(CachedOrigin::Disk)
        );
    }

    #[test]
    fn orbit_filing_account_switch_and_refusals_evict_the_cached_identity() {
        let dir = tempfile::tempdir().expect("tempdir");
        seeded(dir.path(), "nick", &[("t1", 7)]);
        let hub = Arc::new(ScriptedHub::default());
        let mut sync = sync_with(&hub, ProjectIdentityCache::new(dir.path()));
        shown(sync.confirm(&who("https://hub.a", "nick")));

        // Another account: nick's identity goes at once and the new one has no cache.
        assert!(matches!(
            sync.confirm(&who("https://hub.a", "beast")),
            ProjectSyncApplied::Cleared
        ));
        assert!(sync.filings().is_none());
        // Back to nick on the same Hub: an account switch keeps each account's file.
        shown(sync.confirm(&who("https://hub.a", "nick")));
        // Another Hub for the same account name is another scope, and the Hub it replaced has
        // its file revoked: coming back finds nothing until a live read records it again.
        assert!(matches!(
            sync.confirm(&who("https://hub.b", "nick")),
            ProjectSyncApplied::Cleared
        ));
        assert!(matches!(
            sync.confirm(&who("https://hub.a", "nick")),
            ProjectSyncApplied::Cleared
        ));
        assert!(sync.filings().is_none());
        hub.push_json(&body(&[("t1", 7)], &rocket()));
        shown(run(&mut sync));

        // A 403 on project-sync clears what is shown and revokes the file.
        hub.push(refused(403));
        assert!(matches!(run(&mut sync), ProjectSyncApplied::Cleared));
        assert!(sync.filings().is_none());
        let mut fresh = sync_with(
            &Arc::new(ScriptedHub::default()),
            ProjectIdentityCache::new(dir.path()),
        );
        assert!(
            matches!(
                fresh.confirm(&who("https://hub.a", "nick")),
                ProjectSyncApplied::Kept
            ),
            "revoked on disk: nothing to hydrate"
        );

        // A 401 on the profile fetch signs out: nothing shows, nothing more is recorded.
        hub.push_json(&body(&[("t1", 7)], &rocket()));
        shown(run(&mut sync));
        assert!(matches!(sync.sign_out(), ProjectSyncApplied::Cleared));
        assert!(sync.filings().is_none());
        assert!(authorization_withdrawn(&ProfileError::Gateway {
            code: "unauthorized".to_owned(),
            message: "no".to_owned(),
            status: 401,
        }));
        assert!(!authorization_withdrawn(&ProfileError::Unreachable(
            "down".to_owned()
        )));
    }

    /// The `/conn/me` answers Orbit's handler is held to (`contracts/conn-me.json`).
    const CONN_ME_CONTRACT: &str = include_str!("../../../../../../contracts/conn-me.json");

    /// A Gateway answering `/conn/me` exactly as Orbit's current one does, over a connection whose
    /// verified TLS chain named Fleet Root `fleet_ca` (`None`: no key id in the chain).
    struct CurrentGateway {
        fleet_ca: Option<&'static str>,
    }

    impl conn_desktop::orbit::GatewayTransport for CurrentGateway {
        fn send(
            &self,
            request: conn_desktop::orbit::GatewayRequest,
        ) -> conn_desktop::orbit::gateway::BoxFuture<
            '_,
            Result<GatewayResponse, conn_desktop::orbit::GatewayError>,
        > {
            assert_eq!(request.path, "/me");
            let contract: Value = serde_json::from_str(CONN_ME_CONTRACT).expect("contract");
            let body = contract["unbound"].to_string();
            Box::pin(async move { Ok(GatewayResponse { status: 200, body }) })
        }

        fn hub_identity(&self) -> Option<String> {
            self.fleet_ca
                .map(|key| format!("https://gateway.orbit#fleet-ca={key}"))
        }
    }

    /// What the profile fetch confirms from a `/conn/me` answer through `gateway`: the real
    /// client and decoder, as `fetch_orbit_profile` reads it.
    fn answered(gateway: CurrentGateway) -> (OrbitNode, Option<ConfirmedHubAccount>) {
        let client = OrbitProfileClient::new(Arc::new(gateway));
        let node = futures::executor::block_on(client.me()).expect("the contract answer decodes");
        let who = ConfirmedHubAccount::of_answer(&client, &node);
        (node, who)
    }

    /// Against the Gateway Orbit runs now, which sends no Node id, a replaced Hub (another Fleet
    /// Root behind the same origin, the same node name) never shows its predecessor's cached
    /// identity: not after the replacement, not after a transient failure, not in a fresh
    /// process. The old Hub's file is revoked.
    #[test]
    fn orbit_filing_current_gateway_hub_replacement_evicts_by_fleet_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (node, hub_a) = answered(CurrentGateway {
            fleet_ca: Some("e6a13fbd"),
        });
        assert_eq!(node.id, 0, "Orbit's current /conn/me sends no Node id");
        let hub_a = hub_a.expect("the verified chain named the Hub");

        let hub = Arc::new(ScriptedHub::default());
        let mut sync = sync_with(&hub, ProjectIdentityCache::new(dir.path()));
        assert!(!sync.set_identity(node.id));
        assert!(matches!(sync.confirm(&hub_a), ProjectSyncApplied::Kept));
        hub.push_json(&body(&[("t1", 7)], &rocket()));
        shown(run(&mut sync));

        // Replaced: another Fleet Root, the same origin, the same node name, still no Node id.
        let (node, hub_b) = answered(CurrentGateway {
            fleet_ca: Some("8f1a7f7c"),
        });
        let hub_b = hub_b.expect("confirmed");
        assert_eq!(node.id, 0);
        assert!(
            !sync.set_identity(node.id),
            "the Node id cannot tell the Hubs apart"
        );
        assert_ne!(hub_a, hub_b);
        assert!(matches!(sync.confirm(&hub_b), ProjectSyncApplied::Cleared));
        assert!(sync.filings().is_none());
        hub.push(Err(conn_desktop::orbit::GatewayError::Network(
            "down".to_owned(),
        )));
        assert!(matches!(run(&mut sync), ProjectSyncApplied::Kept));
        assert!(
            sync.filings().is_none(),
            "a transient failure shows nothing old"
        );

        // A fresh process on the new Hub has nothing to show.
        let mut fresh = sync_with(
            &Arc::new(ScriptedHub::default()),
            ProjectIdentityCache::new(dir.path()),
        );
        assert!(matches!(fresh.confirm(&hub_b), ProjectSyncApplied::Kept));
        assert!(fresh.filings().is_none());
        // And the old Hub's file is gone, not merely shadowed.
        let mut old = sync_with(
            &Arc::new(ScriptedHub::default()),
            ProjectIdentityCache::new(dir.path()),
        );
        assert!(matches!(old.confirm(&hub_a), ProjectSyncApplied::Kept));
        assert!(old.filings().is_none());
    }

    /// A connection whose chain named no Fleet Root confirms nothing: the cache is never used.
    #[test]
    fn orbit_filing_no_verified_hub_identity_confirms_nothing() {
        let (node, who) = answered(CurrentGateway { fleet_ca: None });
        assert_eq!(node.name, "phone");
        assert_eq!(who, None);
    }

    /// On an older Gateway that sends Node ids, a replaced Hub (a new Orbit Node id behind the
    /// same Gateway origin and node name) never shows its predecessor's cached identity.
    #[test]
    fn orbit_filing_hub_replacement_never_rehydrates_the_old_hubs_identity() {
        let gateway = "https://gateway.orbit";
        let dir = tempfile::tempdir().expect("tempdir");
        let hub = Arc::new(ScriptedHub::default());
        let mut sync = sync_with(&hub, ProjectIdentityCache::new(dir.path()));
        assert!(!sync.set_identity(1));
        sync.confirm(&who_on_node(gateway, "nick", 1));
        hub.push_json(&body(&[("t1", 7)], &rocket()));
        shown(run(&mut sync));

        // The Hub is replaced: Node 2, same origin, same node name.
        assert!(sync.set_identity(2));
        assert!(sync.filings().is_none());
        assert!(
            matches!(
                sync.confirm(&who_on_node(gateway, "nick", 2)),
                ProjectSyncApplied::Kept
            ),
            "the new Hub has no cache of its own yet"
        );
        assert!(sync.filings().is_none());
        // Its first read fails transiently: still nothing of the old Hub's.
        hub.push(Err(conn_desktop::orbit::GatewayError::Network(
            "down".to_owned(),
        )));
        assert!(matches!(run(&mut sync), ProjectSyncApplied::Kept));
        assert!(sync.filings().is_none());

        // A fresh process on the new Hub finds nothing to show either.
        let mut fresh = sync_with(
            &Arc::new(ScriptedHub::default()),
            ProjectIdentityCache::new(dir.path()),
        );
        assert!(!fresh.set_identity(2));
        assert!(matches!(
            fresh.confirm(&who_on_node(gateway, "nick", 2)),
            ProjectSyncApplied::Kept
        ));
        assert!(fresh.filings().is_none());
        // And the old Hub's file was revoked on replacement, not just shadowed.
        let mut old = sync_with(
            &Arc::new(ScriptedHub::default()),
            ProjectIdentityCache::new(dir.path()),
        );
        assert!(matches!(
            old.confirm(&who_on_node(gateway, "nick", 1)),
            ProjectSyncApplied::Kept
        ));
    }

    /// The Hub identity a confirmation carries changes with the Node id the Hub assigned.
    #[test]
    fn orbit_filing_scope_carries_the_hub_assigned_node_id() {
        let gateway = "https://gateway.orbit";
        assert_ne!(
            who_on_node(gateway, "nick", 1),
            who_on_node(gateway, "nick", 2)
        );
        assert_eq!(who_on_node(gateway, "nick", 0).hub, gateway);
        assert_eq!(
            who_on_node(gateway, "nick", 2).hub,
            "https://gateway.orbit#node=2"
        );
    }

    #[test]
    fn orbit_filing_confirms_only_the_node_the_hub_named() {
        let named = who("https://gateway.orbit", "  nick  ");
        assert_eq!(named.account, "nick");
        let unnamed = OrbitNode {
            id: 85,
            name: " ".to_owned(),
            wireguard_ip: String::new(),
            profile: None,
            profile_channel: None,
        };
        assert_eq!(
            ConfirmedHubAccount::of("https://gateway.orbit", &unnamed),
            None,
            "a node id never stands in for the account"
        );
    }

    pub(crate) fn panel_fetch(profile_id: i64, version: i64, items: Value) -> OrbitFetchResult {
        let profile = OrbitProfile {
            id: profile_id,
            name: "Profile".into(),
            settings_version: version,
            updated_at: "now".into(),
        };
        OrbitFetchResult {
            node: OrbitNode {
                id: 1,
                name: "node".into(),
                wireguard_ip: "10.0.0.1".into(),
                profile: Some(profile),
                profile_channel: None,
            },
            profiles: Vec::new(),
            fleet: OrbitFleet::default(),
            project_sync: None,
            confirmed: None,
            settings: Some(OrbitProfileSettings {
                profile_id,
                version,
                workspaces: Vec::new(),
                updated_at: "now".into(),
                document: Map::from_iter([("panels".into(), json!({"schema":2,"items":items}))]),
                panels_json: None,
                sections: Some(BTreeMap::from([(
                    "panels".into(),
                    SectionMeta {
                        version,
                        updated_at: None,
                        updated_by: None,
                    },
                )])),
            }),
        }
    }

    #[test]
    fn a_refresh_started_before_a_route_write_cannot_undo_its_confirmation() {
        let mut state = OrbitSyncState::default();
        let items = json!([{"id":"radar","driver":"orbit","url":"https://radar.test"}]);
        let fetched = panel_fetch(7, 5, items.clone());
        state.apply_fetch(fetched.clone(), Appearance::Dark, false);
        let mut edited = items.clone();
        edited[0]["previewUrl"] = json!("https://new.test");
        let saved = panel_fetch(7, 6, edited).settings.unwrap();
        state
            .apply_saved_panel_edit(state.binding_generation, &saved)
            .unwrap();
        let confirmed = state.snapshot.clone();

        let effects = state.apply_fetch(fetched, Appearance::Dark, false);
        assert!(!effects.panels_changed);
        assert_eq!(state.profile_panels[0].effective_url(), "https://new.test");
        assert_eq!(state.snapshot, confirmed);

        // Another section can advance the profile version while panels stays at v6.
        let mut same_section = panel_fetch(7, 6, items.clone());
        same_section.settings.as_mut().unwrap().version += 1;
        let effects = state.apply_fetch(same_section, Appearance::Dark, false);
        assert!(!effects.panels_changed);
        assert_eq!(state.profile_panels[0].effective_url(), "https://new.test");
        assert_eq!(state.snapshot.panels, confirmed.panels);

        // A different profile's lower version is authoritative for that profile.
        let effects = state.apply_fetch(panel_fetch(8, 1, items), Appearance::Dark, false);
        assert!(effects.panels_changed);
        assert_eq!(
            state.profile_panels[0].effective_url(),
            "https://radar.test"
        );
        assert_eq!(state.snapshot.panels_version, 1);
        assert_eq!(state.snapshot.profile_version, 1);
    }

    #[test]
    fn builtin_only_profile_changes_refresh_the_catalog() {
        let mut state = OrbitSyncState::default();
        for (version, enabled) in [(7, false), (8, true)] {
            let items = json!([{"id":"api-addon","driver":"builtin","enabled":enabled}]);
            assert!(
                state
                    .apply_fetch(panel_fetch(1, version, items), Appearance::Dark, false)
                    .panels_changed
            );
            assert!(state.profile_panels.is_empty());
            assert_eq!(
                state
                    .profile_panel_section()
                    .unwrap()
                    .disabled_ids()
                    .contains("api-addon"),
                !enabled
            );
        }
    }

    #[test]
    fn an_unbound_node_drops_its_profile_panels() {
        let panels = vec![OrbitPanelDescriptor {
            id: "orbit".to_owned(),
            name: "Orbit".to_owned(),
            icon: None,
            url: "https://orbit.test".to_owned(),
            preview_url: None,
            orbit_project: None,
            orbit_project_id: None,
            needs_project: false,
            platforms: Vec::new(),
            capabilities: vec!["api.send".to_owned()],
            webmcp: false,
            tools: Vec::new(),
        }];
        let mut state = OrbitSyncState {
            profile_panels: panels.clone(),
            ..OrbitSyncState::default()
        };
        state.snapshot.panels = panels;
        let unbound = OrbitFetchResult {
            node: OrbitNode {
                id: 1,
                name: "node".to_owned(),
                wireguard_ip: "10.0.0.1".to_owned(),
                profile: None,
                profile_channel: None,
            },
            profiles: Vec::new(),
            settings: None,
            fleet: OrbitFleet::default(),
            project_sync: None,
            confirmed: None,
        };
        let effects = state.apply_fetch(unbound.clone(), Appearance::Dark, false);
        assert!(effects.panels_changed);
        assert!(state.profile_panels.is_empty() && state.snapshot.panels.is_empty());
        assert!(
            !state
                .apply_fetch(unbound, Appearance::Dark, false)
                .panels_changed
        );
    }
}
