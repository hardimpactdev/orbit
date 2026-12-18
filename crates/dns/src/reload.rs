//! The zone file, live: its `(dev, ino, mtime, len)` is checked every poll interval, and a change is read, parsed and
//! validated before the new zone replaces the one being served. Writers publish the file by an atomic rename, which
//! always gives a new inode, so a swap is seen even within one mtime tick.
//!
//! - A missing file (the moment of a rename, or before the first zone) changes nothing: the last zone keeps serving.
//! - An unreadable, malformed or invalid file is logged once and changes nothing; the next change is read again.
//! - Before the first valid zone the server does not listen. It listens on every address of the file: the
//!   `WireGuard` `listen` (or `--listen` in its place) and the optional `lan` address, each on `--port`.
//! - A new file binds the addresses not yet served before anything changes. When any bind fails, the listeners just
//!   bound are stopped and the last valid zone and listeners keep serving; the bind is tried again on the next change
//!   of the file, not on every poll. When all succeed, the zone is swapped in and listeners for addresses the file no
//!   longer names are retired.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    net::SocketAddr,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{Arc, RwLock},
    time::Duration,
};

use orbit_vpn_zone::Published;

use crate::{
    Options,
    server::{self, Handler, Listener, Locals, Shared, Upstreams},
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

/// Serves the zone file until the process ends.
pub(crate) async fn run(options: Options) {
    let zone: Shared = Arc::new(RwLock::new(Arc::default()));
    let locals: Locals = Arc::default();
    let upstreams = if options.upstreams.is_empty() {
        Upstreams::ResolvConf(options.resolv_conf.clone())
    } else {
        Upstreams::Fixed(options.upstreams.clone())
    };
    let handler = Handler {
        zone: Arc::clone(&zone),
        locals: Arc::clone(&locals),
        upstreams,
        timeout: options.upstream_timeout,
    };
    let mut seen: Option<Stamp> = None;
    // Keyed by the address asked for: with port 0 the bound port differs.
    let mut listening: BTreeMap<SocketAddr, Listener> = BTreeMap::new();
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
        let mut published = match load(&options.zone) {
            Ok(published) => published,
            Err(err) => {
                tracing::error!(%err, "zone refused: keeping the last valid zone");
                continue;
            }
        };
        if let Some(listen) = options.listen {
            published.listen = listen;
        }
        let desired: BTreeSet<SocketAddr> = published
            .listeners()
            .into_iter()
            .map(|ip| SocketAddr::new(ip, options.port))
            .collect();

        let mut fresh = Vec::new();
        let mut failed = None;
        for &asked in &desired {
            if listening.get(&asked).is_some_and(|l| !l.is_finished()) {
                continue;
            }
            match server::serve(asked, handler.clone()) {
                Ok(listener) => fresh.push((asked, listener)),
                Err(err) => {
                    failed = Some((asked, err));
                    break;
                }
            }
        }
        if let Some((asked, err)) = failed {
            for (_, listener) in fresh {
                listener.stop().await;
            }
            tracing::error!(%err, address = %asked, "private DNS listen failed: keeping the last valid config");
            continue;
        }

        let records = published.zone.records.len();
        let suffixes = published.zone.suffixes.len();
        *zone.write().expect("zone lock") = Arc::new(published.zone);
        tracing::info!(records, suffixes, "zone loaded");
        for (asked, listener) in fresh {
            tracing::info!(address = %listener.bound(), "private DNS serving");
            // A listener that stopped on its own is replaced.
            if let Some(previous) = listening.insert(asked, listener) {
                previous.stop().await;
            }
        }
        let retired: Vec<SocketAddr> = listening
            .keys()
            .filter(|asked| !desired.contains(asked))
            .copied()
            .collect();
        *locals.write().expect("locals lock") = listening
            .iter()
            .filter(|(asked, _)| desired.contains(asked))
            .map(|(_, listener)| listener.bound())
            .collect();
        for asked in retired {
            if let Some(listener) = listening.remove(&asked) {
                let bound = listener.bound();
                listener.stop().await;
                tracing::info!(address = %bound, "private DNS retired");
            }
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
