//! macOS policy-down / reality-up coordinator: local policy cache (`managed-cache.json`),
//! single observed snapshot (tools, available updates, processes), single local mutation mutex
//! serializing `Orbit.app` actions with Hub orders, and instant push notifications to local
//! IPC subscribers.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use orbit_agent::Uplink;
use orbit_proto::state::ToolUpdateState;
use orbit_proto::{ask, managed};
use serde::Serialize;
use tokio::sync::{Mutex as AsyncMutex, watch};

use super::app_permissions::{AppPermissions, Probe, SystemProbe};
use super::{config, host};

/// How often the macOS agent runs upstream outdated checks in the background.
pub const OUTDATED_CHECK_INTERVAL: Duration = Duration::from_secs(30 * 60);

const MANAGED_FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// The first wait before a failed policy fetch runs again; it doubles up to [`POLICY_RETRY_MAX`].
pub const POLICY_RETRY_MIN: Duration = Duration::from_secs(5);
pub const POLICY_RETRY_MAX: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Default, Serialize)]
pub struct ObservedSnapshot {
    pub tools: Vec<host::ToolItem>,
    pub processes: Vec<host::ProcessItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updates_checked_at: Option<DateTime<Utc>>,
}

/// Observed upstream update availability per manager (`manager -> package -> ToolUpdateState`).
pub type ToolUpdatesMap = BTreeMap<String, BTreeMap<String, ToolUpdateState>>;

#[derive(Debug, Clone, Default)]
struct CachedUpdates {
    tool_updates: ToolUpdatesMap,
    checked_at: Option<DateTime<Utc>>,
    /// When each manager's own check last succeeded.
    managers_checked_at: BTreeMap<String, DateTime<Utc>>,
}

/// Shared state connecting the macOS observer, the watcher of the Hub's policy, the Hub's orders, and
/// local `Orbit.app` IPC push stream.
pub struct MacSync {
    state_dir: String,
    managed: RwLock<managed::Inventory>,
    /// Unfiltered latest scanned items so policy updates (adopt/remove) can re-filter immediately.
    raw_tools: RwLock<Vec<host::ToolItem>>,
    raw_processes: RwLock<Vec<host::ProcessItem>>,
    cached_updates: RwLock<CachedUpdates>,
    observed: RwLock<ObservedSnapshot>,
    mutation_lock: Arc<AsyncMutex<()>>,
    snapshot_tx: watch::Sender<u64>,
    /// Whether macOS lets Orbit Agent manage other developers' apps.
    pub permissions: AppPermissions,
}

impl MacSync {
    /// Initializes from the persisted local policy cache so `Orbit.app` stays functional offline.
    pub fn new(state_dir: impl Into<String>) -> Self {
        Self::with_probe(state_dir, Box::new(SystemProbe))
    }

    pub fn with_probe(state_dir: impl Into<String>, probe: Box<dyn Probe>) -> Self {
        let state_dir = state_dir.into();
        let managed = config::load_managed_cache(&state_dir);
        let (snapshot_tx, _) = watch::channel(0u64);
        Self {
            state_dir,
            managed: RwLock::new(managed),
            raw_tools: RwLock::new(Vec::new()),
            raw_processes: RwLock::new(Vec::new()),
            cached_updates: RwLock::new(CachedUpdates::default()),
            observed: RwLock::new(ObservedSnapshot::default()),
            mutation_lock: Arc::new(AsyncMutex::new(())),
            permissions: AppPermissions::new(probe, snapshot_tx.clone()),
            snapshot_tx,
        }
    }

    /// The single local mutex serializing `Orbit.app` mutations with incoming Hub orders.
    pub fn mutation_lock(&self) -> Arc<AsyncMutex<()>> {
        Arc::clone(&self.mutation_lock)
    }

    /// Subscribes to monotonic snapshot revision updates for push-based local IPC streams.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.snapshot_tx.subscribe()
    }

    /// Signals every subscribed `Orbit.app` IPC client to emit a fresh snapshot immediately.
    pub fn notify_ui(&self) {
        self.snapshot_tx
            .send_modify(|rev| *rev = rev.wrapping_add(1));
    }

    pub fn managed_inventory(&self) -> managed::Inventory {
        self.managed.read().expect("managed inventory lock").clone()
    }

    pub fn snapshot(&self) -> ObservedSnapshot {
        self.observed
            .read()
            .expect("observed snapshot lock")
            .clone()
    }

    /// The updates of the latest check and its time, for 30 s `NodeState` heartbeats. A manager whose part of that check
    /// failed, or looked at no package, is left out: the Hub then keeps its last answer with its own, older time.
    pub fn cached_updates(&self) -> (ToolUpdatesMap, Option<DateTime<Utc>>) {
        let guard = self.cached_updates.read().expect("cached updates lock");
        let updates = guard
            .tool_updates
            .iter()
            .filter(|(manager, updates)| {
                !updates.is_empty()
                    && guard.managers_checked_at.get(*manager).copied() == guard.checked_at
            })
            .map(|(manager, updates)| (manager.clone(), updates.clone()))
            .collect();
        (updates, guard.checked_at)
    }

    /// Every manager's last successful check, each with its own time.
    pub fn manager_checks(&self) -> (ToolUpdatesMap, BTreeMap<String, DateTime<Utc>>) {
        let guard = self.cached_updates.read().expect("cached updates lock");
        (
            guard.tool_updates.clone(),
            guard.managers_checked_at.clone(),
        )
    }

    /// Replaces the active managed policy inventory, persists `managed-cache.json`, re-filters the
    /// current observed snapshot so removed items drop immediately, and pushes to `Orbit.app`.
    pub fn set_managed(&self, inventory: managed::Inventory) {
        if let Err(err) = config::save_managed_cache(&self.state_dir, &inventory) {
            tracing::warn!(%err, "failed to persist managed policy cache");
        }
        *self.managed.write().expect("managed inventory lock") = inventory;
        self.rebuild_filtered_snapshot();
    }

    /// Fetches the node's authoritative managed policy inventory from the Hub.
    pub async fn sync_policy_from_hub(&self, hub: &Uplink) -> Result<managed::Inventory, String> {
        let reply = hub
            .ask(ask::MANAGED, Vec::new(), MANAGED_FETCH_TIMEOUT)
            .await
            .map_err(|err| format!("failed to query Hub for adopted tools: {err}"))?;
        let inv: managed::Inventory = serde_json::from_slice(&reply)
            .map_err(|err| format!("invalid managed inventory from Hub: {err}"))?;
        self.set_managed(inv.clone());
        Ok(inv)
    }

    /// Scans the host and refreshes the shared observed snapshot, merging any succeeded upstream
    /// update checks into `cached_updates` and pushing the new snapshot to `Orbit.app`.
    pub fn refresh_observed_blocking(
        &self,
        primary_user: Option<&str>,
        mode: host::ScanMode,
    ) -> Result<ObservedSnapshot, String> {
        let scan = host::scan_all_tools(primary_user, mode)?;
        let processes = host::scan_processes(primary_user).unwrap_or_default();
        Ok(self.apply_scan(scan, processes, mode, Utc::now()))
    }

    /// Applies an observed tool and process scan to the shared cache and notifies IPC subscribers.
    pub fn apply_scan(
        &self,
        mut scan: host::FullToolScan,
        processes: Vec<host::ProcessItem>,
        mode: host::ScanMode,
        now: DateTime<Utc>,
    ) -> ObservedSnapshot {
        let checked_at = {
            let mut cache = self.cached_updates.write().expect("cached updates lock");
            if mode == host::ScanMode::WithOutdated && !scan.tool_updates.is_empty() {
                for (mgr, updates) in scan.tool_updates {
                    cache.managers_checked_at.insert(mgr.clone(), now);
                    cache.tool_updates.insert(mgr, updates);
                }
                cache.checked_at = Some(now);
            }
            host::apply_cached_updates(&mut scan.items, &cache.tool_updates);
            cache.checked_at
        };
        *self.raw_tools.write().expect("raw tools lock") = scan.items;
        *self.raw_processes.write().expect("raw processes lock") = processes;
        self.rebuild_filtered_snapshot_with_checked_at(checked_at)
    }

    fn rebuild_filtered_snapshot(&self) -> ObservedSnapshot {
        let checked_at = self
            .cached_updates
            .read()
            .expect("cached updates lock")
            .checked_at;
        self.rebuild_filtered_snapshot_with_checked_at(checked_at)
    }

    fn rebuild_filtered_snapshot_with_checked_at(
        &self,
        updates_checked_at: Option<DateTime<Utc>>,
    ) -> ObservedSnapshot {
        let managed = self.managed_inventory();
        let raw_tools = self.raw_tools.read().expect("raw tools lock").clone();
        let raw_processes = self
            .raw_processes
            .read()
            .expect("raw processes lock")
            .clone();
        let tools = if managed.tools.is_empty() {
            Vec::new()
        } else {
            host::filter_managed_tools(raw_tools, &managed.tools)
        };
        let processes = if managed.processes.is_empty() {
            Vec::new()
        } else {
            host::filter_managed_processes(raw_processes, &managed.processes)
        };
        let snapshot = ObservedSnapshot {
            tools,
            processes,
            updates_checked_at,
        };
        *self.observed.write().expect("observed snapshot lock") = snapshot.clone();
        self.notify_ui();
        snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, kind: &str, current: &str) -> host::ToolItem {
        host::ToolItem {
            name: name.into(),
            kind: kind.into(),
            package: None,
            current: current.into(),
            latest: current.into(),
            outdated: false,
            needs_quit: false,
            ..Default::default()
        }
    }

    #[test]
    fn policy_cache_persists_to_disk_and_drops_removed_items_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_string_lossy().into_owned();
        let sync = MacSync::new(&state_dir);
        let mut rx = sync.subscribe();

        sync.set_managed(managed::Inventory {
            tools: vec![
                managed::Tool {
                    id: 1,
                    manager: "brew".into(),
                    package: "ripgrep".into(),
                    display_name: None,
                    pinned: false,
                    ..Default::default()
                },
                managed::Tool {
                    id: 2,
                    manager: "brew-cask".into(),
                    package: "ghostty".into(),
                    display_name: None,
                    pinned: true,
                    ..Default::default()
                },
            ],
            processes: vec![],
        });
        assert!(rx.has_changed().unwrap());
        let _ = *rx.borrow_and_update();

        // Reloading into a fresh offline MacSync restores the cached policy from disk.
        let offline = MacSync::new(&state_dir);
        assert_eq!(offline.managed_inventory().tools.len(), 2);
        assert!(offline.managed_inventory().tools[1].pinned);

        // Apply an outdated scan, then remove `ghostty` from policy: it drops immediately.
        let now = Utc::now();
        let scan = host::FullToolScan {
            items: vec![
                tool("ripgrep", "formula", "14.1.0"),
                tool("ghostty", "cask", "1.3.0"),
            ],
            observed_managers: vec!["brew".into(), "brew-cask".into()],
            tool_updates: BTreeMap::from([
                ("brew".into(), BTreeMap::new()),
                (
                    "brew-cask".into(),
                    BTreeMap::from([(
                        "ghostty".into(),
                        ToolUpdateState {
                            available_version: Some("1.4.0".into()),
                            needs_quit: true,
                            ..Default::default()
                        },
                    )]),
                ),
            ]),
            ..Default::default()
        };
        let snap = sync.apply_scan(scan, vec![], host::ScanMode::WithOutdated, now);
        assert_eq!(snap.tools.len(), 2);
        assert!(
            snap.tools
                .iter()
                .any(|t| t.name == "ghostty" && t.outdated && t.needs_quit)
        );

        // A subsequent LocalOnly scan keeps the cached outdated flag for ghostty.
        let local = host::FullToolScan {
            items: vec![
                tool("ripgrep", "formula", "14.1.0"),
                tool("ghostty", "cask", "1.3.0"),
            ],
            observed_managers: vec!["brew".into(), "brew-cask".into()],
            tool_updates: BTreeMap::new(),
            ..Default::default()
        };
        let snap = sync.apply_scan(local, vec![], host::ScanMode::LocalOnly, now);
        assert!(
            snap.tools
                .iter()
                .any(|t| t.name == "ghostty" && t.outdated && t.latest == "1.4.0")
        );

        // Only brew answers the next check: brew-cask keeps its last answer with its own time, and the heartbeat does not
        // pass it off as checked now.
        let later = now + chrono::Duration::minutes(30);
        let partial = host::FullToolScan {
            items: vec![
                tool("ripgrep", "formula", "14.1.0"),
                tool("ghostty", "cask", "1.3.0"),
            ],
            observed_managers: vec!["brew".into(), "brew-cask".into()],
            tool_updates: BTreeMap::from([(
                "brew".into(),
                BTreeMap::from([(
                    "ripgrep".into(),
                    ToolUpdateState {
                        checked_version: Some("14.1.0".into()),
                        ..Default::default()
                    },
                )]),
            )]),
            ..Default::default()
        };
        sync.apply_scan(partial, vec![], host::ScanMode::WithOutdated, later);
        let (reported, checked_at) = sync.cached_updates();
        assert_eq!(checked_at, Some(later));
        assert_eq!(reported.keys().collect::<Vec<_>>(), ["brew"]);
        let (updates, times) = sync.manager_checks();
        assert!(updates["brew-cask"].contains_key("ghostty"));
        assert_eq!((times["brew"], times["brew-cask"]), (later, now));

        // Removing ghostty on Hub drops it immediately from the pushed snapshot.
        sync.set_managed(managed::Inventory {
            tools: vec![managed::Tool {
                id: 1,
                manager: "brew".into(),
                package: "ripgrep".into(),
                display_name: None,
                pinned: false,
                ..Default::default()
            }],
            processes: vec![],
        });
        let snap = sync.snapshot();
        assert_eq!(snap.tools.len(), 1);
        assert_eq!(snap.tools[0].name, "ripgrep");
        assert!(rx.has_changed().unwrap());
    }

    #[test]
    fn orbit_apps_come_from_the_policy_without_a_scan_and_are_never_upgraded() {
        let dir = tempfile::tempdir().unwrap();
        let sync = MacSync::new(dir.path().to_string_lossy());
        let managed_tool = |manager: &str, package: &str| managed::Tool {
            manager: manager.into(),
            package: package.into(),
            ..Default::default()
        };
        let sha = "1111111111111111111111111111111111111111";
        let installed = managed::Tool {
            display_name: Some("Sample App".into()),
            installed_version: Some(sha.into()),
            status: Some("installed".into()),
            ..managed_tool("orbit", "sample-app")
        };
        let failed = managed::Tool {
            status: Some("failed".into()),
            failed_operation: Some("install".into()),
            ..managed_tool("orbit", "broken-app")
        };

        // No scan has run: the rows come from the policy alone, without the core agent Tool.
        sync.set_managed(managed::Inventory {
            tools: vec![
                installed.clone(),
                failed.clone(),
                managed_tool("orbit", "orbit-agent"),
                managed_tool("brew", "ripgrep"),
            ],
            processes: vec![],
        });
        let rows = sync.snapshot().tools;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "Sample App");
        assert_eq!(rows[0].package_key(), "sample-app");
        assert_eq!(rows[0].current, sha);
        assert_eq!(rows[1].name, "broken-app");
        assert_eq!(rows[1].current, "");
        assert_eq!(rows[1].status.as_deref(), Some("failed"));
        assert_eq!(rows[1].failed_operation.as_deref(), Some("install"));
        for row in &rows {
            assert_eq!((row.kind.as_str(), row.manager()), ("orbit", "orbit"));
            assert!(!row.outdated);
        }

        // A scanned Homebrew row is unchanged beside them.
        let scanned = tool("ripgrep", "formula", "14.1.0");
        let scan = host::FullToolScan {
            items: vec![scanned.clone()],
            ..Default::default()
        };
        let mut rows = sync
            .apply_scan(scan, vec![], host::ScanMode::LocalOnly, Utc::now())
            .tools;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], scanned);

        // Even an `orbit` row marked outdated stays out of the local upgrade path.
        for row in &mut rows {
            row.outdated = true;
        }
        let managed = sync.managed_inventory().tools;
        assert_eq!(
            host::resolve_managed_upgrades(&[], &rows, &managed).unwrap(),
            [("brew".to_owned(), "ripgrep".to_owned())]
        );
        for target in ["orbit:sample-app", "brew:sample-app", "sample-app"] {
            assert!(
                host::resolve_managed_upgrades(&[target.into()], &rows, &managed).is_err(),
                "{target}"
            );
        }

        // The rows follow the next policy: a settled install, then a removal.
        sync.set_managed(managed::Inventory {
            tools: vec![managed::Tool {
                installed_version: Some(sha.into()),
                status: Some("installed".into()),
                failed_operation: None,
                ..failed
            }],
            processes: vec![],
        });
        let rows = sync.snapshot().tools;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].current, sha);
        assert_eq!(rows[0].status.as_deref(), Some("installed"));
        sync.set_managed(managed::Inventory::default());
        assert!(sync.snapshot().tools.is_empty());
    }
}
