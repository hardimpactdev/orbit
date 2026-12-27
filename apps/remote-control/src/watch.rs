//! Keeps a [`Snapshot`] of the service's files current without polling.
//!
//! [`spawn`] watches each file's folder with `notify` (FSEvents on macOS). Any event that names
//! one of the files, or the folder itself, or asks for a rescan, wakes one reload. A reload reads
//! every file again off the runtime thread and publishes the snapshot when it changed. Writing a
//! temporary file and renaming it over the old one (atomic replacement) is one such event, so
//! Orbit Agent's writes take effect at once, without a restart.
//!
//! The folders are created (0700) before they are watched, since a watch needs its folder.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use notify::{EventKind, RecursiveMode, Watcher as _};
use tokio::sync::{Notify, watch};

use crate::{
    auth::Trust,
    config::{self, Paths, ScreenConfig},
};

/// Everything the service reads from its files, at one moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub hub_key: Result<[u8; 32], String>,
    pub instance: Result<u64, String>,
    pub node: Option<Result<orbit_proto::host_link::Node, String>>,
    pub screen: Result<ScreenConfig, String>,
    paths: Arc<Paths>,
}

impl Snapshot {
    /// Reads every file. Blocking.
    #[must_use]
    pub fn load(paths: &Paths) -> Self {
        Self {
            hub_key: config::load_hub_key(&paths.hub_key),
            instance: if paths.node.is_some() {
                Err("host mode".into())
            } else {
                config::load_instance(&paths.instance)
            },
            node: paths.node.as_deref().map(config::load_node),
            screen: config::load_screen(&paths.screen),
            paths: Arc::new(paths.clone()),
        }
    }

    /// FSEvents can still be queued when a new viewer arrives. Recheck the
    /// host files before consuming a token, off the video and runtime threads.
    pub(crate) async fn current_for_admission(self) -> Option<Self> {
        if self.node.is_none() {
            return Some(self);
        }
        tokio::task::spawn_blocking(move || Self::load(&self.paths))
            .await
            .ok()
    }

    pub fn identity(&self) -> Option<orbit_proto::host_link::Identity> {
        Some(orbit_proto::host_link::Identity {
            hub_key: *self.hub_key.as_ref().ok()?,
            target: self.node.as_ref()?.as_ref().ok()?.clone(),
        })
    }

    /// The key and Instance tokens are checked against, while both files are valid.
    #[must_use]
    pub fn trust(&self) -> Option<Trust> {
        Some(Trust {
            hub_key: *self.hub_key.as_ref().ok()?,
            instance_id: *self.instance.as_ref().ok()?,
        })
    }

    /// Whether `config.json` turns the screen view on. Unreadable is off.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.screen.as_ref().is_ok_and(|s| s.enabled)
    }

    /// The helper's socket.
    #[must_use]
    pub fn socket(&self) -> PathBuf {
        if self.node.is_some() {
            return self.paths.default_socket.clone();
        }
        self.screen
            .as_ref()
            .ok()
            .and_then(|s| s.socket_path.clone())
            .unwrap_or_else(|| self.paths.default_socket.clone())
    }

    /// One line for the log: what is usable and what is not, never the key itself.
    #[must_use]
    pub fn describe(&self) -> String {
        let state = |r: Result<(), &String>| match r {
            Ok(()) => "ok".to_owned(),
            Err(e) => format!("invalid ({e})"),
        };
        format!(
            "hub key {}, identity {}, screen view {}",
            state(self.hub_key.as_ref().map(|_| ())),
            if let Some(node) = &self.node {
                node.as_ref()
                    .map(|n| n.node.clone())
                    .unwrap_or_else(|_| "invalid node".into())
            } else {
                match &self.instance {
                    Ok(id) => id.to_string(),
                    Err(e) => format!("invalid ({e})"),
                }
            },
            match &self.screen {
                Ok(s) if s.enabled => "on".to_owned(),
                Ok(_) => "off".to_owned(),
                Err(e) => format!("off ({e})"),
            }
        )
    }
}

/// Stops watching when dropped.
pub struct WatchGuard {
    _watcher: notify::RecommendedWatcher,
    task: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for WatchGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WatchGuard").finish_non_exhaustive()
    }
}

impl Drop for WatchGuard {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts watching `paths` and returns the current snapshot's receiver. Call it inside a tokio
/// runtime.
///
/// # Errors
/// A folder cannot be created or watched.
pub fn spawn(paths: Paths) -> std::io::Result<(watch::Receiver<Snapshot>, WatchGuard)> {
    let dirs = paths.watched_dirs();
    for dir in &dirs {
        config::create_private_dir(dir)?;
    }
    let wake = Arc::new(Notify::new());
    let files: Vec<PathBuf> = vec![
        paths.hub_key.clone(),
        paths.node.clone().unwrap_or_else(|| paths.instance.clone()),
        paths.screen.clone(),
    ];
    let relevant = {
        let dirs = dirs.clone();
        move |path: &Path| {
            files.iter().any(|f| same_file(f, path)) || dirs.iter().any(|d| same_file(d, path))
        }
    };
    let on_event = {
        let wake = wake.clone();
        move |event: notify::Result<notify::Event>| {
            let reload = match &event {
                Ok(event) => {
                    event.need_rescan()
                        || matches!(event.kind, EventKind::Other)
                        || event.paths.is_empty()
                        || event.paths.iter().any(|p| relevant(p))
                }
                // The watcher may have lost events: read everything again.
                Err(_) => true,
            };
            if reload {
                wake.notify_one();
            }
        }
    };
    let mut watcher = notify::recommended_watcher(on_event).map_err(std::io::Error::other)?;
    for dir in &dirs {
        watcher
            .watch(dir, RecursiveMode::NonRecursive)
            .map_err(std::io::Error::other)?;
    }
    // Read after the watch is in place, so no write between the two is missed.
    let first = Snapshot::load(&paths);
    crate::log!("remote-control: {}", first.describe());
    let (tx, rx) = watch::channel(first);
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                () = wake.notified() => {}
                () = tx.closed() => return,
            }
            let paths = paths.clone();
            let Ok(next) = tokio::task::spawn_blocking(move || Snapshot::load(&paths)).await else {
                continue;
            };
            tx.send_if_modified(|current| {
                if *current == next {
                    return false;
                }
                crate::log!("remote-control: reloaded: {}", next.describe());
                *current = next;
                true
            });
        }
    });
    Ok((
        rx,
        WatchGuard {
            _watcher: watcher,
            task,
        },
    ))
}

/// Whether two paths name the same entry, allowing for FSEvents reporting `/private/var/...`
/// for `/var/...` and similar symlinked prefixes.
pub(crate) fn same_file(watched: &Path, event: &Path) -> bool {
    if watched == event {
        return true;
    }
    if watched.file_name() != event.file_name() {
        return false;
    }
    let canonical = |p: &Path| {
        p.parent()
            .and_then(|dir| std::fs::canonicalize(dir).ok())
            .map(|dir| dir.join(p.file_name().unwrap_or_default()))
    };
    canonical(watched).is_some_and(|w| Some(w) == canonical(event))
}

#[cfg(test)]
#[path = "watch_tests.rs"]
pub(crate) mod tests;
