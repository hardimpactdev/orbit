//! Saved requests (`GET`/`POST /api/requests`): where a session's store is, the project it may
//! reach, and the store work that must never block the service.
//!
//! - **Where.** A session reaches a store only when it holds the bridge switch, the shell marked
//!   its registration trusted with a store root, and its registration id is 1-64 of
//!   `[a-z0-9-]`: `api-addon` (the bundled API Client) reads `<root>/api-requests.json`, any
//!   other registration `<root>/panel-requests/<id>.json`. A remote panel is no exception.
//! - **Scope.** The shell names the current project (`current`); every project a session was
//!   shown stays `held` under its store key, so a save that flushes after a switch still lands
//!   where it was read. A session never re-keys a held project id under another environment:
//!   the shell must open a new session (a new bearer) for that, so a late save of the old page
//!   cannot reach the new environment's bucket. A panel of General names General
//!   (`ApiProjectScope::general`): one bucket per Mac, under a scope value no project id has.
//! - **Blocking.** Every store operation (read, write, legacy migration) takes a cross-process
//!   file lock. Each store has one worker task that runs its operations in order, each on the
//!   blocking pool, so a lock held by another process stalls only that store's requests: never
//!   a Tokio worker, the command loop, the event streams or the exit.
//! - **Close.** A page that used its store gets a bounded wait on close
//!   ([`CLOSE_BARRIER`]): `GET`s of other sessions on the same store wait for it, so a reopened
//!   panel reads after the closing page's last save.

use conn_api_client::store::ApiProjectScope;
use conn_panel_service_proto::{BridgeSessionId, RequestsScopeConfig, SessionConfig};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};

/// The bundled API Client's registration: it keeps the desktop's own store file.
pub const API_CLIENT_REGISTRATION: &str = "api-addon";
/// How long other pages on a store wait for a closing page's last save.
pub const CLOSE_BARRIER: Duration = Duration::from_millis(2500);

/// The store file a configuration reaches, if any (see the module docs).
#[must_use]
pub fn store_path(config: &SessionConfig) -> Option<PathBuf> {
    if !config.capabilities.api_send || !config.requests_store_trusted {
        return None;
    }
    let root = config.requests_store_root.as_ref()?;
    let id = config.registration_id.as_deref()?;
    let file_safe = (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !file_safe {
        return None;
    }
    // One canonical spelling per store, so its operations share one worker.
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
    Some(if id == API_CLIENT_REGISTRATION {
        root.join("api-requests.json")
    } else {
        root.join("panel-requests").join(format!("{id}.json"))
    })
}

/// The projects a session has been shown, or General.
#[derive(Debug, Default)]
pub(crate) struct Scope {
    pub(crate) current: Option<String>,
    /// Raw project id to store key.
    pub(crate) held: HashMap<String, String>,
}

/// A scope change the session refuses: the project id is held under another environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ambiguous;

/// One session's access to its store.
#[derive(Clone, Debug)]
pub(crate) struct Access {
    pub(crate) path: PathBuf,
    pub(crate) scope: Arc<Mutex<Scope>>,
    /// Set once the page reads or writes: only such a page gets the close wait.
    pub(crate) used: Arc<AtomicBool>,
}

impl Access {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            scope: Arc::default(),
            used: Arc::default(),
        }
    }

    pub(crate) fn used(&self) -> bool {
        self.used.load(Ordering::Acquire)
    }

    /// Whether `scope` may be applied (see the module docs).
    pub(crate) fn check(&self, scope: Option<&RequestsScopeConfig>) -> Result<(), Ambiguous> {
        let Some(next) = scope.and_then(project_scope) else {
            return Ok(());
        };
        let held = self.scope.lock().unwrap_or_else(PoisonError::into_inner);
        match held.held.get(&next.project) {
            Some(key) if key != next.key() => Err(Ambiguous),
            _ => Ok(()),
        }
    }

    /// Applies `scope` (checked with [`Access::check`] first) and queues the legacy migration
    /// on the store's worker, ahead of anything the page asks next.
    pub(crate) fn apply(&self, scope: Option<&RequestsScopeConfig>, stores: &Stores) {
        let next = scope.and_then(project_scope);
        let mut state = self.scope.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(next) = next else {
            state.current = None;
            return;
        };
        if state
            .held
            .get(&next.project)
            .is_some_and(|key| key != next.key())
        {
            return;
        }
        state.current = Some(next.project.clone());
        state
            .held
            .insert(next.project.clone(), next.key().to_owned());
        drop(state);
        let path = self.path.clone();
        let scope = Arc::clone(&self.scope);
        stores.submit(&self.path, move || {
            if next.migrate_legacy(&path).is_err() {
                // As the in-process bridge does: a project whose requests could not move is
                // not reachable.
                let mut state = scope.lock().unwrap_or_else(PoisonError::into_inner);
                if state.held.get(&next.project).map(String::as_str) == Some(next.key()) {
                    state.held.remove(&next.project);
                }
                if state.current.as_deref() == Some(next.project.as_str()) {
                    state.current = None;
                }
            }
        });
    }

    /// The current project and its store key.
    pub(crate) fn current(&self) -> (Option<String>, Option<String>) {
        let state = self.scope.lock().unwrap_or_else(PoisonError::into_inner);
        let key = state
            .current
            .as_ref()
            .and_then(|project| state.held.get(project))
            .cloned();
        (state.current.clone(), key)
    }

    /// The store key of a held project.
    pub(crate) fn held_key(&self, project: &str) -> Option<String> {
        self.scope
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .held
            .get(project)
            .cloned()
    }
}

fn project_scope(scope: &RequestsScopeConfig) -> Option<ApiProjectScope> {
    ApiProjectScope::from_parts(&scope.environment, &scope.project, scope.primary)
}

type Job = Box<dyn FnOnce() + Send>;

/// A closing page's wait.
#[derive(Debug)]
struct Barrier {
    owner: BridgeSessionId,
    deadline: tokio::time::Instant,
    done: watch::Sender<bool>,
}

/// Every store's worker and close waits.
#[derive(Debug, Default)]
pub(crate) struct Stores {
    workers: Mutex<HashMap<PathBuf, mpsc::UnboundedSender<Job>>>,
    barriers: Mutex<HashMap<PathBuf, Vec<Barrier>>>,
}

impl Stores {
    /// Queues `job` on `path`'s worker; jobs of one store run one at a time, in order, on the
    /// blocking pool. Call inside the runtime.
    pub(crate) fn submit(&self, path: &Path, job: impl FnOnce() + Send + 'static) {
        let mut workers = self.workers.lock().unwrap_or_else(PoisonError::into_inner);
        let mut job: Job = Box::new(job);
        if let Some(worker) = workers.get(path) {
            match worker.send(job) {
                Ok(()) => return,
                Err(mpsc::error::SendError(back)) => job = back,
            }
        }
        let (worker, mut jobs) = mpsc::unbounded_channel::<Job>();
        tokio::spawn(async move {
            while let Some(job) = jobs.recv().await {
                // A panicking job only fails its own request.
                let _ = tokio::task::spawn_blocking(job).await;
            }
        });
        let _ = worker.send(job);
        workers.insert(path.to_path_buf(), worker);
    }

    /// Runs `op` on `path`'s worker and waits for its result; `None` when it never ran.
    pub(crate) async fn run<T: Send + 'static>(
        &self,
        path: &Path,
        op: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let (tx, rx) = oneshot::channel();
        self.submit(path, move || {
            let _ = tx.send(op());
        });
        rx.await.ok()
    }

    /// Registers `owner`'s close wait on `path`.
    pub(crate) fn begin_close(&self, path: &Path, owner: BridgeSessionId) {
        let (done, _) = watch::channel(false);
        let mut barriers = self.barriers.lock().unwrap_or_else(PoisonError::into_inner);
        let now = tokio::time::Instant::now();
        let list = barriers.entry(path.to_path_buf()).or_default();
        list.retain(|barrier| barrier.deadline > now && barrier.owner != owner);
        list.push(Barrier {
            owner,
            deadline: now + CLOSE_BARRIER,
            done,
        });
    }

    /// Ends `owner`'s close waits (its session closed).
    pub(crate) fn end_close(&self, owner: BridgeSessionId) {
        let mut barriers = self.barriers.lock().unwrap_or_else(PoisonError::into_inner);
        for list in barriers.values_mut() {
            list.retain(|barrier| {
                if barrier.owner == owner {
                    let _ = barrier.done.send(true);
                    false
                } else {
                    true
                }
            });
        }
        barriers.retain(|_, list| !list.is_empty());
    }

    /// Waits until every other session's close wait on `path` ended or ran out.
    pub(crate) async fn wait_for_closes(&self, path: &Path, reader: BridgeSessionId) {
        let waits: Vec<(tokio::time::Instant, watch::Receiver<bool>)> = {
            let barriers = self.barriers.lock().unwrap_or_else(PoisonError::into_inner);
            barriers
                .get(path)
                .into_iter()
                .flatten()
                .filter(|barrier| barrier.owner != reader)
                .map(|barrier| (barrier.deadline, barrier.done.subscribe()))
                .collect()
        };
        for (deadline, mut done) in waits {
            let _ = tokio::time::timeout_at(deadline, done.wait_for(|done| *done)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use conn_panel_service_proto::SessionCapabilities;

    fn config(id: &str) -> SessionConfig {
        SessionConfig {
            panel_id: "p".into(),
            registration_id: Some(id.into()),
            is_remote: true,
            mounted_origin: Some("https://panel.test".into()),
            static_root: None,
            entry_rel_path: None,
            capabilities: SessionCapabilities { api_send: true },
            context_key: None,
            upstream_key: None,
            upstream_connected: false,
            orbit_tasks_status: Default::default(),
            observe_api_responses: false,
            requests_store_trusted: true,
            requests_store_root: Some("/nonexistent-root".into()),
            requests_origin: None,
            requests_scope: None,
            mcp_store_path: None,
            mcp_context: None,
            mcp_editor_visible: false,
            nodes_route: None,
            owner_panel_key: None,
            host_compat_fingerprint: None,
            cef_page_id: None,
            cef_document_id: None,
            cef_nav_seq: None,
            cef_host_incarnation: None,
            webmcp_console_prefix: None,
            webmcp_invocation_key: None,
        }
    }

    #[test]
    fn store_paths_follow_the_registration_and_the_grant() {
        assert_eq!(
            store_path(&config("api-addon")),
            Some(PathBuf::from("/nonexistent-root/api-requests.json")),
            "the API Client keeps the desktop's file, remote or not"
        );
        assert_eq!(
            store_path(&config("tasks-1")),
            Some(PathBuf::from(
                "/nonexistent-root/panel-requests/tasks-1.json"
            )),
            "another registration"
        );
        for bad in ["", "A", "a.b", "../x", &"a".repeat(65)] {
            assert_eq!(store_path(&config(bad)), None, "{bad:?}");
        }
        let mut untrusted = config("api-addon");
        untrusted.requests_store_trusted = false;
        assert_eq!(store_path(&untrusted), None, "untrusted");
        let mut no_switch = config("api-addon");
        no_switch.capabilities.api_send = false;
        assert_eq!(store_path(&no_switch), None, "no switch");
    }

    #[test]
    fn a_held_project_is_never_rekeyed_under_another_environment() {
        let access = Access::new(PathBuf::from("/x.json"));
        let a = RequestsScopeConfig {
            environment: "env-a".into(),
            project: "p".into(),
            primary: false,
        };
        let b = RequestsScopeConfig {
            environment: "env-b".into(),
            ..a.clone()
        };
        assert_eq!(access.check(Some(&a)), Ok(()), "first");
        // Applying needs a runtime only for the migration, which a non-primary scope skips
        // inside the job; the job itself is queued, so run inside a runtime.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let stores = Stores::default();
        rt.block_on(async { access.apply(Some(&a), &stores) });
        let key_a = access.current().1.expect("key");
        assert_eq!(access.check(Some(&b)), Err(Ambiguous), "env b refused");
        assert_eq!(access.held_key("p"), Some(key_a), "env a kept");
        assert_eq!(access.check(None), Ok(()), "none is fine");
    }
}
