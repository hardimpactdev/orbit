//! The zone file, live: its `(dev, ino, mtime, len)` is checked every poll interval, and a change is read, parsed and
//! validated before the new zone replaces the one being served. Writers publish the file by an atomic rename, which
//! always gives a new inode, so a swap is seen even within one mtime tick.
//!
//! - A missing file (the moment of a rename, or before the first zone) changes nothing: the last zone keeps serving.
//! - An unreadable, malformed or invalid file is logged once and changes nothing; the next change is read again.
//! - Before the first valid zone the server does not listen. It listens on `--listen`, else the file's `listen`, and
//!   moves when a later file names another address.

use std::{
    fs,
    io::ErrorKind,
    net::SocketAddr,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{Arc, RwLock},
    time::Duration,
};

use orbit_vpn_zone::Published;
use tokio::task::JoinHandle;

use crate::{
    Options,
    server::{self, Handler, Shared, Upstreams},
};

/// How often the zone file is checked by default.
pub(crate) const POLL: Duration = Duration::from_millis(500);

/// What tells one version of the file from the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    dev: u64,
    ino: u64,
    mtime: (i64, i64),
    len: u64,
}

impl Stamp {
    /// The file's stamp, or `None` while it does not exist.
    pub(crate) fn of(path: &Path) -> std::io::Result<Option<Self>> {
        match fs::metadata(path) {
            Ok(m) => Ok(Some(Self {
                dev: m.dev(),
                ino: m.ino(),
                mtime: (m.mtime(), m.mtime_nsec()),
                len: m.len(),
            })),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// The file's envelope, refused when unreadable, malformed or invalid.
pub(crate) fn load(path: &Path) -> Result<Published, String> {
    let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let published: Published =
        serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    published
        .zone
        .validate()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(published)
}

/// The listener and the address it serves.
struct Listening {
    asked: SocketAddr,
    task: JoinHandle<()>,
}

/// Serves the zone file until the process ends.
pub(crate) async fn run(options: Options) {
    let zone: Shared = Arc::new(RwLock::new(Arc::default()));
    let upstreams = if options.upstreams.is_empty() {
        Upstreams::ResolvConf(options.resolv_conf.clone())
    } else {
        Upstreams::Fixed(options.upstreams.clone())
    };
    let mut seen: Option<Stamp> = None;
    let mut listening: Option<Listening> = None;
    let mut ticks = tokio::time::interval(options.poll);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let stamp = match Stamp::of(&options.zone) {
            Ok(Some(stamp)) => stamp,
            // Mid-rename, or not written yet: keep serving what is loaded and read it when it is back.
            Ok(None) => {
                if seen.take().is_some() {
                    tracing::warn!(zone = %options.zone.display(), "zone file missing: keeping the last valid zone");
                }
                continue;
            }
            Err(err) => {
                if seen.take().is_some() {
                    tracing::error!(%err, zone = %options.zone.display(), "zone file unreadable: keeping the last valid zone");
                }
                continue;
            }
        };
        if seen == Some(stamp) {
            continue;
        }
        seen = Some(stamp);
        let published = match load(&options.zone) {
            Ok(published) => published,
            Err(err) => {
                tracing::error!(%err, "zone refused: keeping the last valid zone");
                continue;
            }
        };
        let records = published.zone.records.len();
        let suffixes = published.zone.suffixes.len();
        *zone.write().expect("zone lock") = Arc::new(published.zone);
        tracing::info!(records, suffixes, "zone loaded");

        let asked = SocketAddr::new(options.listen.unwrap_or(published.listen), options.port);
        if listening
            .as_ref()
            .is_some_and(|current| current.asked == asked && !current.task.is_finished())
        {
            continue;
        }
        let handler = Handler {
            zone: Arc::clone(&zone),
            listen: asked,
            upstreams: upstreams.clone(),
            timeout: options.upstream_timeout,
        };
        match server::serve(asked, handler) {
            Ok((task, bound)) => {
                if let Some(previous) = listening.replace(Listening { asked, task }) {
                    previous.task.abort();
                }
                tracing::info!(address = %bound, "private DNS serving");
            }
            // The previous listener, if any, keeps serving the new zone.
            Err(err) => tracing::error!(%err, address = %asked, "private DNS listen failed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "orbit-dns-reload-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn an_atomic_rename_changes_the_stamp_and_bad_files_are_refused() {
        let dir = dir();
        let file = dir.join("dns.json");
        assert_eq!(Stamp::of(&file).unwrap(), None);
        fs::write(
            &file,
            r#"{"listen":"127.0.0.1","zone":{"records":{"gateway.orbit":"10.6.0.2"}}}"#,
        )
        .unwrap();
        let first = Stamp::of(&file).unwrap().unwrap();
        assert_eq!(load(&file).unwrap().zone.records.len(), 1);

        // Same length, same content, written beside it and renamed over: a new inode.
        let next = dir.join("dns.json.next");
        fs::copy(&file, &next).unwrap();
        fs::rename(&next, &file).unwrap();
        assert_ne!(Stamp::of(&file).unwrap().unwrap(), first);

        fs::write(&file, "{").unwrap();
        assert!(load(&file).is_err());
        fs::write(
            &file,
            r#"{"listen":"127.0.0.1","zone":{"records":{"Not A Name":"10.6.0.2"}}}"#,
        )
        .unwrap();
        assert!(load(&file).unwrap_err().contains("vpn.dns_zone_invalid"));
        fs::write(&file, r#"{"listen":"127.0.0.1","zone":{},"extra":1}"#).unwrap();
        assert!(load(&file).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
