//! The node's `<prefix>-caddy`, driven through its admin API on `/run/<prefix>-caddy/admin.sock`.
//!
//! The agent keeps what Caddy serves in its [`State`] (one root-only file) and builds Caddy's whole JSON
//! configuration from it ([`build::config`]). Every change runs under one in-process [`tokio::sync::Mutex`]: it takes the
//! state, changes it, sends Caddy the change and, once Caddy applied it, saves the state. So no two admin writes ever
//! interleave, and a write never works from a state another write is changing.
//!
//! - The Hub's set of sites ([`Caddy::reconcile`]) replaces the agent's, except the sites it names as kept (another
//!   Operation changes them). Every change keeps what only the agent knows (the merge rule in [`build`]): a sleeping
//!   Instance's swapped upstream and each production Instance's live release.
//! - Production release switches and switch-backs use `PATCH /id/route-<id>` for each affected route. Development
//!   power and address changes also patch routes. A new or removed site can change TLS policy or the listener list,
//!   so site reconciliation can use `POST /load`. [`Caddy::bootstrap`] always loads the whole configuration.
//!
//! Caddy saves every applied configuration and starts from the last one (`caddy run --resume`), so a reboot serves
//! the same routes before the agent runs.

#![cfg(target_os = "linux")]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::dbg_macro,
        clippy::todo,
        clippy::undocumented_unsafe_blocks,
        clippy::panic_in_result_fn
    )
)]

pub mod build;
pub mod client;
pub mod config;
#[cfg(any(test, feature = "test-util"))]
#[allow(
    clippy::unwrap_used,
    reason = "opt-in test fixture shared with agent wake tests"
)]
pub mod live_test_support;
pub mod metrics;
pub mod site;
pub mod state;

use std::future::Future;
use std::path::PathBuf;
use std::sync::OnceLock;

use serde::Serialize;
use tokio::sync::{Mutex, MutexGuard, Notify};

pub use build::Base;
pub use client::Admin;
pub use site::{Dial, Site};
pub use state::{Authority, Listener, MetricsListener, State, Visited};

/// How a change reached Caddy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Applied {
    /// The configuration did not change.
    Unchanged,
    /// `PATCH /id/route-<id>` of the touched routes.
    Patched,
    /// One `POST /load` of the whole configuration.
    Loaded,
}

/// The node's Caddy: its admin socket, its configuration's base, and the agent's state behind one mutex.
#[derive(Debug)]
pub struct Caddy {
    admin: Admin,
    /// The node's settings the configuration takes. A role converge may change them (a coexistence port).
    base: std::sync::Mutex<Base>,
    state_path: PathBuf,
    cache: Mutex<Cache>,
    calendar_changed: Notify,
}

#[derive(Debug, Default)]
struct Cache {
    /// The state as Caddy last applied it; read from `state_path` on first use.
    state: Option<State>,
    /// The configuration Caddy last applied from this process. Unknown after an agent start, so the first change
    /// loads the whole configuration.
    applied: Option<config::Config>,
}

/// The state, held under the admin mutex.
#[derive(Debug)]
pub struct Held<'a> {
    caddy: &'a Caddy,
    guard: MutexGuard<'a, Cache>,
}

impl Caddy {
    pub fn new(
        admin_socket: impl Into<PathBuf>,
        base: Base,
        state_path: impl Into<PathBuf>,
    ) -> Self {
        Self {
            admin: Admin::new(admin_socket),
            base: std::sync::Mutex::new(base),
            state_path: state_path.into(),
            cache: Mutex::default(),
            calendar_changed: Notify::new(),
        }
    }

    /// The admin API on Caddy's socket.
    pub fn admin(&self) -> &Admin {
        &self.admin
    }

    /// Waits for the wake calendar to change.
    pub fn calendar_changed(&self) -> impl Future<Output = ()> + '_ {
        self.calendar_changed.notified()
    }

    /// The node's settings the next configuration takes.
    pub fn base(&self) -> Base {
        self.base.lock().expect("caddy base").clone()
    }

    fn set_base(&self, base: Base) {
        *self.base.lock().expect("caddy base") = base;
    }

    /// Takes the admin mutex. Every admin write goes through the returned [`Held`].
    pub async fn hold(&self) -> Result<Held<'_>, String> {
        let mut guard = self.cache.lock().await;
        if guard.state.is_none() {
            guard.state = Some(State::read(&self.state_path)?);
        }
        Ok(Held { caddy: self, guard })
    }

    /// Loads the whole configuration for the current state (role install and converge, or after Caddy started from
    /// its base configuration). With `reread`, Caddy reads the files the configuration names again, such as a new
    /// intermediate at the same paths.
    pub async fn bootstrap(&self, reread: bool) -> Result<Applied, String> {
        let mut held = self.hold().await?;
        let state = held.state().clone();
        held.apply(state, None, reread).await
    }

    /// The Hub's set of sites. The sites in `keep` (Routes another running Operation changes) stay as the node
    /// serves them; every other site the node serves and `sites` does not name goes. Keeps every sleeping swap and
    /// live release.
    pub async fn reconcile(&self, sites: Vec<Site>, keep: &[i64]) -> Result<Applied, String> {
        for site in &sites {
            site.check()?;
        }
        let mut held = self.hold().await?;
        let before = held.state().clone();
        let mut state = before.clone();
        state.sites.retain(|id, _| keep.contains(id));
        for site in sites {
            let domain = site.domain.clone();
            if keep.contains(&site.id) || state.sites.insert(site.id, site).is_some() {
                return Err(format!(
                    "route.input_invalid: a site is sent twice ({domain})"
                ));
            }
        }
        state
            .ingress_checks
            .retain(|id, _| state.sites.contains_key(id));
        if let Some(twice) = duplicate_domain(&state) {
            return Err(format!("route.input_invalid: domain {twice} is sent twice"));
        }
        let touched: Vec<i64> = state
            .sites
            .iter()
            .filter(|(id, site)| before.sites.get(id) != Some(site))
            .map(|(id, _)| *id)
            .collect();
        held.commit(state, &touched).await
    }

    pub async fn configure_cluster(
        &self,
        input: orbit_proto::cluster::Configure,
    ) -> Result<Applied, String> {
        let mut held = self.hold().await?;
        let mut next = held.state().clone();
        if let Some(config) = input.config {
            if self.base().authority.is_none() {
                return Err("pki.no_caddy: no Fleet Root CA on the Node".into());
            }
            next.clusters.insert(input.cluster_id, config);
        } else {
            next.clusters.remove(&input.cluster_id);
        }
        if let Some(twice) = duplicate_domain(&next) {
            return Err(format!("route.input_invalid: domain {twice} is sent twice"));
        }
        held.commit(next, &[]).await
    }

    /// Applies changes to named sites and preserves the rest of the node's configuration.
    pub async fn change_sites(
        &self,
        sites: Vec<Site>,
        remove: &[i64],
        check: Option<uuid::Uuid>,
    ) -> Result<Applied, String> {
        let mut held = self.hold().await?;
        let mut next = held.state().clone();
        for id in remove {
            next.sites.remove(id);
            next.ingress_checks.remove(id);
        }
        let mut touched = remove.to_vec();
        for site in sites {
            site.check()?;
            if touched.contains(&site.id) {
                return Err("route.input_invalid: a site is changed twice".into());
            }
            touched.push(site.id);
            if let Some(check) = check {
                next.ingress_checks.insert(site.id, check);
            } else {
                next.ingress_checks.remove(&site.id);
            }
            next.sites.insert(site.id, site);
        }
        if let Some(domain) = duplicate_domain(&next) {
            return Err(format!(
                "route.input_invalid: domain {domain} is sent twice"
            ));
        }
        held.commit(next, &touched).await
    }

    /// Patches a published proxy Route's upstream, using the live object even after an agent restart.
    pub async fn switch_proxy(&self, id: i64, upstream: String) -> Result<Applied, String> {
        Dial::from_url(&upstream)?;
        let mut held = self.hold().await?;
        let mut next = held.state().clone();
        let site = next
            .sites
            .get_mut(&id)
            .filter(|site| site.instance().is_none() && site.upstream.is_some())
            .ok_or("route.target_conflict: the proxy Route is not published")?;
        site.upstream = Some(upstream);
        let config = build::config(&self.base(), &next);
        let routes = build::site_objects(&config, id);
        self.patch_routes(&mut held, next, config, routes).await
    }

    /// Returns the recorded live release after checking Caddy's installed routes.
    pub async fn release(&self, instance_id: u64) -> Result<Option<Dial>, String> {
        let held = self.hold().await?;
        let state = held.state();
        let routes = build::config(&self.base(), state);
        for (id, expected) in release_routes(&routes, state, instance_id) {
            if self.admin.route(&id).await.map_err(|e| e.to_string())? != expected {
                return Err(format!(
                    "caddy.release_mismatch: {id} differs from the recorded release"
                ));
            }
        }
        Ok(state.releases.get(&instance_id).cloned())
    }

    /// Sets the upstream of the Instance's published routes (`None` serves 503).
    pub async fn switch_release(
        &self,
        instance_id: u64,
        release: Option<Dial>,
    ) -> Result<Applied, String> {
        self.set_release(instance_id, release, Unrouted::Refuse)
            .await
    }

    /// Records the upstream of an Instance whose Routes this node does not publish yet, such as a production
    /// Instance that a transfer brings here: the Routes the Hub publishes later serve it. Routes already published
    /// switch as with [`Self::switch_release`].
    pub async fn record_release(&self, instance_id: u64, release: Dial) -> Result<Applied, String> {
        self.set_release(instance_id, Some(release), Unrouted::Record)
            .await
    }

    async fn set_release(
        &self,
        instance_id: u64,
        release: Option<Dial>,
        unrouted: Unrouted,
    ) -> Result<Applied, String> {
        let mut held = self.hold().await?;
        let mut next = held.state().clone();
        let serving = release.is_some();
        if next.releases.get(&instance_id) != release.as_ref() {
            next.sleeping.remove(&instance_id);
            next.wake_at.remove(&instance_id);
        }
        match release {
            Some(dial) => next.releases.insert(instance_id, dial),
            None => next.releases.remove(&instance_id),
        };

        let config = build::config(&self.base(), &next);
        let routes = release_routes(&config, &next, instance_id);
        if serving && routes.is_empty() && unrouted == Unrouted::Refuse {
            return Err("deployment.route_unavailable: no production route to switch".into());
        }
        self.patch_routes(&mut held, next, config, routes).await
    }

    async fn patch_routes(
        &self,
        held: &mut Held<'_>,
        next: State,
        config: config::Config,
        routes: Vec<(String, config::Route)>,
    ) -> Result<Applied, String> {
        // Read every affected object before writing. Retrying after a crash uses Caddy's actual config, even if the
        // change reached Caddy before we could save the new state.
        let mut changes = Vec::new();
        for (id, route) in routes {
            let previous = self.admin.route(&id).await.map_err(|e| e.to_string())?;
            if previous != route {
                changes.push((Object::Route(id), json(&previous)?, json(&route)?));
            }
        }
        // A live release or a swap changes which Instances the metrics listener proxies.
        let mut metrics_stale = false;
        let metrics = |config: &config::Config| {
            config
                .apps
                .http
                .servers
                .get(build::METRICS)
                .map(|server| server.routes.clone())
        };
        if let Some(wanted) = metrics(&config)
            && metrics(&build::config(&self.base(), held.state())).as_ref() != Some(&wanted)
        {
            match self.admin.get::<Vec<config::Route>>(METRICS_ROUTES).await {
                Ok(previous) if previous != wanted => {
                    changes.push((Object::MetricsRoutes, json(&previous)?, json(&wanted)?));
                }
                Ok(_) => {}
                // The switch still serves the release. The next whole load brings the listener back.
                Err(error) => {
                    tracing::warn!(%error, "caddy metrics listener unreadable, not patching it");
                    metrics_stale = true;
                }
            }
        }
        let cached = held.guard.applied.take();
        let mut attempted = 0;
        let mut state_write_attempted = false;
        let result = async {
            for (object, _, value) in &changes {
                attempted += 1;
                object
                    .patch(&self.admin, value)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            if held.state() != &next {
                state_write_attempted = true;
                next.write(&self.state_path)?;
            }
            Ok::<(), String>(())
        }
        .await;

        if let Err(mut error) = result {
            // A lost response can mean a patch took effect. Restore even the last attempted object.
            for (object, previous, _) in changes[..attempted].iter().rev() {
                if let Err(failure) = object.patch(&self.admin, previous).await {
                    error.push_str(&format!("; restoring {object} failed: {failure}"));
                }
            }
            // Publishing the state may fail at the directory sync after the rename has already happened.
            if state_write_attempted
                && State::read(&self.state_path).is_ok_and(|on_disk| on_disk == next)
                && let Err(failure) = held.state().write(&self.state_path)
            {
                error.push_str(&format!("; restoring the saved routes failed: {failure}"));
            }
            return Err(error);
        }
        if held.state().wake_at != next.wake_at {
            self.calendar_changed.notify_one();
        }
        held.guard.state = Some(next);
        // A switch only verifies its own objects, so it cannot initialize the whole-config cache.
        if cached.is_some() && !metrics_stale {
            held.guard.applied = Some(config);
        }
        Ok(if changes.is_empty() {
            Applied::Unchanged
        } else {
            Applied::Patched
        })
    }

    /// Swaps Instance `instance_id`'s sites to `upstream` while it sleeps (`Some`), or back to their own (`None`). It
    /// patches each affected site. A full load keeps the swap until it is undone.
    /// The sleeping set is `hold().await?.state().sleeping`.
    pub async fn swap_upstream(
        &self,
        instance_id: u64,
        upstream: Option<Dial>,
        wake_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<Applied, String> {
        let mut held = self.hold().await?;
        let mut state = held.state().clone();
        match upstream {
            Some(dial) => state.sleeping.insert(instance_id, dial),
            None => state.sleeping.remove(&instance_id),
        };
        match wake_at {
            Some(at) => state.wake_at.insert(instance_id, at),
            None => state.wake_at.remove(&instance_id),
        };
        let touched = state.sites_of(instance_id);
        held.commit(state, &touched).await
    }

    /// Applies or removes the read-only metrics listener under the Caddy state lock.
    pub async fn set_metrics_listener(
        &self,
        listener: Option<MetricsListener>,
    ) -> Result<Applied, String> {
        let mut held = self.hold().await?;
        let mut state = held.state().clone();
        state.metrics_listener = listener;
        held.commit(state, &[]).await
    }

    /// Sets Reverb's listener for Instances (`None` once the websocket role goes).
    pub async fn set_listener(&self, listener: Option<Listener>) -> Result<Applied, String> {
        let mut held = self.hold().await?;
        let mut state = held.state().clone();
        state.websocket.listener = listener;
        held.commit(state, &[]).await
    }
}

impl Held<'_> {
    /// The state as Caddy last applied it.
    pub fn state(&self) -> &State {
        self.guard
            .state
            .as_ref()
            .expect("hold reads the state before it answers")
    }

    /// Makes Caddy serve `next`. When only the handlers of the `touched` sites' routes differ from what Caddy last
    /// applied, one `PATCH` per touched route; otherwise one `POST /load`. Saves `next` once Caddy applied it.
    pub async fn commit(&mut self, next: State, touched: &[i64]) -> Result<Applied, String> {
        self.apply(next, Some(touched), false).await
    }

    async fn apply(
        &mut self,
        next: State,
        touched: Option<&[i64]>,
        reread: bool,
    ) -> Result<Applied, String> {
        let base = self.caddy.base();
        let after = build::config(&base, &next);
        let applied = self.apply_config(&after, touched, reread).await?;
        for domain in next.presented().difference(&self.state().presented()) {
            build::forget_own_leaf(&base, domain);
        }
        if self.state() != &next {
            next.write(&self.caddy.state_path)?;
            if self.state().wake_at != next.wake_at {
                self.caddy.calendar_changed.notify_one();
            }
            self.guard.state = Some(next);
        }
        self.guard.applied = Some(after);
        Ok(applied)
    }

    async fn apply_config(
        &mut self,
        after: &config::Config,
        touched: Option<&[i64]>,
        reread: bool,
    ) -> Result<Applied, String> {
        // A request that broke off may or may not have been applied. Cache the config again only on success.
        let before = self.guard.applied.take();
        let mut patched_any = false;
        if let (Some(touched), Some(before)) = (touched, &before) {
            if before == after {
                return Ok(Applied::Unchanged);
            }
            if !touched.is_empty()
                && build::without_handlers(before, touched)
                    == build::without_handlers(after, touched)
            {
                let mut patched = Ok(());
                'routes: for id in touched {
                    for (object, route) in build::site_objects(after, *id) {
                        patched = self.caddy.admin.patch_id(&object, &route).await;
                        if patched.is_err() {
                            break 'routes;
                        }
                        patched_any = true;
                    }
                }
                match patched {
                    Ok(()) => return Ok(Applied::Patched),
                    // Caddy does not serve what the state says (its saved configuration went away): the load below
                    // makes it serve the whole state again.
                    Err(e) => {
                        tracing::warn!(error = %e, "caddy patch failed, loading the whole configuration")
                    }
                }
            }
        }
        match self.caddy.admin.load(after, reread).await {
            Ok(()) => Ok(Applied::Loaded),
            Err(error) => {
                if let Some(before) = before.filter(|_| patched_any)
                    && let Err(restore) = self.caddy.admin.load(&before, false).await
                {
                    return Err(format!(
                        "{error}; restoring Caddy configuration failed: {restore}"
                    ));
                }
                Err(error.to_string())
            }
        }
    }

    /// Forgets the state once Caddy is gone.
    pub fn forget(&mut self) -> Result<(), String> {
        match std::fs::remove_file(&self.caddy.state_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("remove {}: {e}", self.caddy.state_path.display())),
        }
        self.guard.state = Some(State::default());
        self.guard.applied = None;
        self.caddy.calendar_changed.notify_one();
        Ok(())
    }
}

/// The metrics listener's routes in Caddy's configuration.
const METRICS_ROUTES: &str = "apps/http/servers/orbit_metrics/routes";

/// An object a switch patches in place.
#[derive(Debug)]
enum Object {
    /// A top-level route by its `@id`.
    Route(String),
    /// Every route of the metrics listener.
    MetricsRoutes,
}

impl Object {
    async fn patch(
        &self,
        admin: &Admin,
        value: &serde_json::Value,
    ) -> Result<(), client::AdminError> {
        match self {
            Self::Route(id) => admin.patch_id(id, value).await,
            Self::MetricsRoutes => admin.patch_config(METRICS_ROUTES, value).await,
        }
    }
}

fn json<T: Serialize>(value: &T) -> Result<serde_json::Value, String> {
    serde_json::to_value(value).map_err(|e| format!("caddy object: {e}"))
}

impl std::fmt::Display for Object {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Route(id) => f.write_str(id),
            Self::MetricsRoutes => f.write_str(build::METRICS),
        }
    }
}

/// The HTTPS routes and coexistence twins of this production Instance.
/// What a release change does when the node publishes none of the Instance's Routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unrouted {
    Refuse,
    Record,
}

fn release_routes(
    config: &config::Config,
    state: &State,
    instance_id: u64,
) -> Vec<(String, config::Route)> {
    state
        .sites
        .values()
        .filter(|site| site.release == Some(instance_id))
        .flat_map(|site| build::site_objects(config, site.id))
        .collect()
}

/// A duplicate among local sites or among Cluster proxies.
fn duplicate_domain(state: &State) -> Option<String> {
    let mut seen = std::collections::BTreeSet::new();
    state
        .sites
        .values()
        .map(|s| s.domain.as_str())
        .find(|domain| !seen.insert(*domain))
        .or_else(|| {
            // A transfer onto the Router installs the local site before its proxy is withdrawn.
            seen.clear();
            state
                .clusters
                .values()
                .flat_map(|c| c.proxies.iter().map(|p| p.domain.as_str()))
                .find(|domain| !seen.insert(*domain))
        })
        .map(str::to_owned)
}

/// The node's Caddy at `admin_socket`, with `state`; the configuration takes `base` from now on.
pub fn node_at(admin_socket: &str, base: Base, state: &str) -> &'static Caddy {
    static NODE: OnceLock<Caddy> = OnceLock::new();
    let node = NODE.get_or_init(|| Caddy::new(admin_socket, base.clone(), state));
    node.set_base(base);
    node
}

/// Runs `future` to its end from the agent's blocking action threads.
pub fn block_on<F: Future>(future: F) -> Result<F::Output, String> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => Ok(handle.block_on(future)),
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map(|rt| rt.block_on(future))
            .map_err(|e| format!("caddy runtime: {e}")),
    }
}
