//! The node's `<prefix>-caddy`, driven through its admin API on `/run/<prefix>-caddy/admin.sock`.
//!
//! The agent keeps what Caddy serves in its [`State`] (one root-only file) and builds Caddy's whole JSON
//! configuration from it ([`build::config`]). Every change runs under one in-process [`tokio::sync::Mutex`]: it takes the
//! state, changes it, sends Caddy the change and, once Caddy applied it, saves the state. So no two admin writes ever
//! interleave, and a write never works from a state another write is changing.
//!
//! - The Gateway's set of sites ([`Caddy::reconcile`]) replaces the agent's, except the sites it names as kept (another
//!   Operation changes them). Every change keeps what only the agent knows (the merge rule in [`build`]): a sleeping
//!   Instance's swapped upstream and each production Instance's live release.
//! - A change that touches only some sites' handlers (a custom Route's new target, a production Instance's first
//!   release) is one `PATCH /id/route-<id>` per touched route. Any other change (a new or removed Route, a new domain,
//!   another publication) is one `POST /load` of the whole configuration, since it also changes the TLS policies or
//!   the server list. [`Caddy::bootstrap`] always loads the whole configuration.
//! - A sleep, a wake, a development Instance's new address and a switch between releases change no configuration:
//!   Caddy reads an Instance's upstream per request from its file ([`build::upstream_files`]), which the change
//!   replaces under the mutex before Caddy is told anything. Every reload of Caddy 2.11 closes the connections its old
//!   servers accepted but had not read yet, so a swap that reloaded would drop requests.
//!
//! Caddy saves every applied configuration and starts from the last one (`caddy run --resume`), so a reboot serves
//! the same routes before the agent runs.

pub mod build;
pub mod client;
pub mod config;
pub mod metrics;
pub mod site;
pub mod state;

use std::future::Future;
use std::path::PathBuf;
use std::sync::OnceLock;

use serde::Serialize;
use tokio::sync::{Mutex, MutexGuard};

pub use build::Base;
pub use client::Admin;
pub use site::{Dial, Site};
pub use state::{Authority, Listener, Registry, State};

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
        }
    }

    /// The admin API on Caddy's socket.
    pub fn admin(&self) -> &Admin {
        &self.admin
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
        held.load_with(state, reread).await
    }

    /// The Gateway's set of sites. The sites in `keep` (Routes another running Operation changes) stay as the node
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

    /// The live release of production Instance `instance_id`.
    pub async fn release(&self, instance_id: u64) -> Result<Option<Dial>, String> {
        Ok(self
            .hold()
            .await?
            .state()
            .releases
            .get(&instance_id)
            .cloned())
    }

    /// Switches production Instance `instance_id`'s sites to `release` (`None`: they answer 503). Caddy reads the live
    /// release's address from the Instance's file on each request, so a switch between releases replaces that file
    /// and reloads nothing; only the first release and the last one change the configuration (`PATCH /id/route-<id>`).
    pub async fn switch_release(
        &self,
        instance_id: u64,
        release: Option<Dial>,
    ) -> Result<Applied, String> {
        let mut held = self.hold().await?;
        let mut state = held.state().clone();
        let touched = state.sites_of(instance_id);
        match release {
            Some(dial) => state.releases.insert(instance_id, dial),
            None => state.releases.remove(&instance_id),
        };
        held.commit(state, &touched).await
    }

    /// Swaps Instance `instance_id`'s sites to `upstream` while it sleeps (`Some`), or back to their own (`None`). It
    /// replaces each site's upstream file and changes no configuration. A full load keeps the swap until it is undone.
    /// The sleeping set is `hold().await?.state().sleeping`.
    pub async fn swap_upstream(
        &self,
        instance_id: u64,
        upstream: Option<Dial>,
    ) -> Result<Applied, String> {
        let mut held = self.hold().await?;
        let mut state = held.state().clone();
        match upstream {
            Some(dial) => state.sleeping.insert(instance_id, dial),
            None => state.sleeping.remove(&instance_id),
        };
        let touched = state.sites_of(instance_id);
        held.commit(state, &touched).await
    }

    /// Sets the websocket role's registry endpoint. `None` (the role goes) drops Reverb's listener too; while Caddy
    /// does not run it only updates the state, which the next load serves.
    pub async fn set_registry(&self, registry: Option<Registry>) -> Result<Applied, String> {
        let mut held = self.hold().await?;
        let mut state = held.state().clone();
        if registry.is_none() {
            state.websocket.listener = None;
        }
        state.websocket.registry = registry;
        if state.websocket.registry.is_none() && !self.admin.socket().exists() {
            held.stage(state)?;
            return Ok(Applied::Unchanged);
        }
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
        let base = self.caddy.base();
        let after = build::config(&base, &next);
        // Caddy reads the files on each request: they hold the new upstreams before Caddy serves a site that dials one.
        write_files(&build::upstream_files(&base, &next))?;
        let Some(before) = self.guard.applied.clone() else {
            return self.load(next).await;
        };
        if before == after {
            return self.save(next, after, Applied::Unchanged);
        }
        if !touched.is_empty()
            && build::without_handlers(&before, touched) == build::without_handlers(&after, touched)
        {
            let mut patched = Ok(());
            for id in touched {
                for (object, route) in build::site_objects(&after, *id) {
                    patched = self.caddy.admin.patch_id(&object, &route).await;
                    if patched.is_err() {
                        break;
                    }
                }
            }
            match patched {
                Ok(()) => return self.save(next, after, Applied::Patched),
                // Caddy does not serve what the state says (its saved configuration went away): the load below
                // makes it serve the whole state again.
                Err(e) => {
                    tracing::warn!(error = %e, "caddy patch failed, loading the whole configuration")
                }
            }
        }
        self.load(next).await
    }

    /// One `POST /load` of the whole configuration for `next`; saves `next` once Caddy applied it.
    pub async fn load(&mut self, next: State) -> Result<Applied, String> {
        self.load_with(next, false).await
    }

    async fn load_with(&mut self, next: State, reread: bool) -> Result<Applied, String> {
        let base = self.caddy.base();
        let config = build::config(&base, &next);
        write_files(&build::upstream_files(&base, &next))?;
        // Unknown until Caddy answers: a load that broke off may or may not have been applied.
        self.guard.applied = None;
        self.caddy
            .admin
            .load(&config, reread)
            .await
            .map_err(|e| e.to_string())?;
        self.save(next, config, Applied::Loaded)
    }

    /// Saves `next` without telling Caddy, which does not run: the next load serves it.
    pub fn stage(&mut self, next: State) -> Result<(), String> {
        let base = self.caddy.base();
        remove_files(
            &build::upstream_files(&base, self.state()),
            &build::upstream_files(&base, &next),
        )?;
        write_files(&build::upstream_files(&base, &next))?;
        next.write(&self.caddy.state_path)?;
        self.guard.state = Some(next);
        self.guard.applied = None;
        Ok(())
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
        Ok(())
    }

    fn save(
        &mut self,
        next: State,
        config: config::Config,
        applied: Applied,
    ) -> Result<Applied, String> {
        if self.guard.state.as_ref() != Some(&next) {
            // Caddy no longer dials the files of gone sites and releases.
            let base = self.caddy.base();
            remove_files(
                &build::upstream_files(&base, self.state()),
                &build::upstream_files(&base, &next),
            )?;
            next.write(&self.caddy.state_path)?;
            self.guard.state = Some(next);
        }
        self.guard.applied = Some(config);
        Ok(applied)
    }
}

/// Replaces each upstream file whose content differs, whole, readable by Caddy. Reads every file first, so a file
/// that is missing or stale (an agent that starts after an upgrade) is written even when the state did not change.
fn write_files(files: &std::collections::BTreeMap<String, String>) -> Result<(), String> {
    for (path, address) in files {
        let file = std::path::Path::new(path);
        if std::fs::read(file).is_ok_and(|now| now == address.as_bytes()) {
            continue;
        }
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        orbit_host::file_publish(
            file,
            address.as_bytes(),
            orbit_host::FileMode {
                owner: None,
                mode: 0o644,
            },
        )
        .map_err(|e| format!("write {}: {e}", file.display()))?;
    }
    Ok(())
}

/// Removes the files in `before` that `after` no longer has.
fn remove_files(
    before: &std::collections::BTreeMap<String, String>,
    after: &std::collections::BTreeMap<String, String>,
) -> Result<(), String> {
    for path in before.keys().filter(|p| !after.contains_key(*p)) {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("remove {path}: {e}")),
        }
    }
    Ok(())
}

/// The domain two sites share, if any.
fn duplicate_domain(state: &State) -> Option<String> {
    let mut seen = std::collections::BTreeSet::new();
    state
        .sites
        .values()
        .find(|s| !seen.insert(s.domain.as_str()))
        .map(|s| s.domain.clone())
}

/// The node's Caddy for these settings. The agent runs one, so there is one admin mutex per process.
pub fn node(s: &crate::executor::roles::Settings) -> &'static Caddy {
    let target = crate::executor::roles::caddy::Target::of(s);
    node_at(&target.admin_socket, *target.base, &target.state)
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

#[cfg(test)]
mod live_tests;
