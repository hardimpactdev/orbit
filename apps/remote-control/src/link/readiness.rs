//! Watch the configured helper socket, including a late creation of its containing directory.

use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use notify::{RecursiveMode, Watcher};
use tokio::sync::{Notify, watch};

use super::{Snapshot, Status};
use crate::{hub::Hub, watch::same_file};

pub(super) struct Helper {
    hub: Arc<Hub>,
    snapshot: watch::Receiver<Snapshot>,
    path: PathBuf,
    wake: Arc<Notify>,
    watcher: Option<notify::RecommendedWatcher>,
}

impl Helper {
    pub(super) fn new(hub: Arc<Hub>, snapshot: watch::Receiver<Snapshot>) -> Self {
        Self {
            hub,
            snapshot,
            path: PathBuf::new(),
            wake: Arc::new(Notify::new()),
            watcher: None,
        }
    }

    pub(super) async fn refresh(&mut self, status: &watch::Sender<Status>) {
        self.path = self.snapshot.borrow_and_update().socket();
        let path = self.path.clone();
        let wake = self.wake.clone();
        let subscription = tokio::task::spawn_blocking(move || subscribe(&path, wake))
            .await
            .map_err(io::Error::other)
            .and_then(|watcher| watcher);
        self.watcher = match subscription {
            Ok(watcher) => Some(watcher),
            Err(error) => {
                crate::log!("remote-control: cannot watch helper socket: {error}");
                None
            }
        };
        self.check(status).await;
    }

    async fn check(&self, status: &watch::Sender<Status>) {
        let ready = self.hub.helper_answers(&self.path).await;
        status.send_modify(|s| s.ready = ready);
    }

    pub(super) async fn follow(mut self, status: watch::Sender<Status>) {
        loop {
            tokio::select! {
                () = self.hub.helper_changed.notified() => self.check(&status).await,
                () = self.wake.notified() => self.refresh(&status).await,
                changed = self.snapshot.changed() => {
                    if changed.is_err() { return; }
                    if self.snapshot.borrow().socket() == self.path { continue; }
                    self.refresh(&status).await;
                }
            }
        }
    }
}

fn subscribe(path: &Path, wake: Arc<Notify>) -> io::Result<notify::RecommendedWatcher> {
    let dir = path
        .ancestors()
        .skip(1)
        .find(|p| p.is_dir())
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    let target = path
        .ancestors()
        .find(|p| p.parent() == Some(dir))
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?
        .to_owned();
    let watched = target.clone();
    let changed = wake.clone();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if event.map_or(true, |e| {
            e.need_rescan()
                || e.paths.is_empty()
                || e.paths
                    .iter()
                    .any(|p| same_file(&watched, p) || watched.parent() == Some(p))
        }) {
            changed.notify_one();
        }
    })
    .map_err(io::Error::other)?;
    watcher
        .watch(dir, RecursiveMode::NonRecursive)
        .map_err(io::Error::other)?;
    // Close the race if an absent directory appeared while we installed the watch.
    if target != path && target.is_dir() {
        wake.notify_one();
    }
    Ok(watcher)
}
