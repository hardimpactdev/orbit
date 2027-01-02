//! The public vulnerability advisories on the node that runs Metrics ([`orbit_proto::advisories`]).
//!
//! [`Store::refresh`] downloads the whole feed of every ecosystem, and is the only part that talks to anybody outside the fleet.
//! It knows nothing about what is installed: the address, the headers and the time of a request are the same for every fleet.
//! [`Store::answer`] matches packages in the copies and sends nothing. What it was asked is neither kept nor logged.
//!
//! A new copy takes the place of the old one only as a whole. After a failed or interrupted check the last good copy stays, and
//! counts as stale. A copy belongs to the address it came from: at another one it is none.

mod catalog;
#[cfg(any(test, feature = "test-fixtures"))]
pub mod fixture;
mod version;

use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Seek as _, Write as _},
    path::PathBuf,
    sync::{Mutex, PoisonError},
    time::Duration,
};

use chrono::{DateTime, TimeDelta, Utc};
use orbit_atomic_file::publish_file;
use orbit_proto::{
    advisories::{Feed, FeedState, Match, Query, Reply},
    dependencies::{Ecosystem, Package},
};
use reqwest::{StatusCode, header};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use catalog::Header;

/// The public export of OSV, with one archive of every advisory for each ecosystem.
pub const ORIGIN: &str = "https://osv-vulnerabilities.storage.googleapis.com";

/// A copy is checked every six hours. That is a clock of its own: no read of a Project or an Instance moves it.
const PERIOD: TimeDelta = TimeDelta::hours(6);
/// After a failure the next try waits this long.
const RETRY: TimeDelta = TimeDelta::hours(1);
/// A copy that nobody confirmed for this long is stale, although no check failed.
const EXPIRES: TimeDelta = TimeDelta::hours(48);

const CONNECT: Duration = Duration::from_secs(10);
const READ: Duration = Duration::from_secs(60);
const DOWNLOAD: Duration = Duration::from_mins(30);
/// The largest archive, npm's, has 0.23 GB.
const MAX_ARCHIVE: u64 = 2 * 1024 * 1024 * 1024;

const MODE: u32 = 0o600;

/// How the checks of a feed at one address went.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Checks {
    /// The address. What was found at another one says nothing about this feed.
    source: String,
    /// The last one that succeeded.
    checked_at: Option<DateTime<Utc>>,
    /// The last one, if it failed.
    failed_at: Option<DateTime<Utc>>,
    /// The one that began and has no result. It is on record before the first request, so that it stays when the agent stops.
    started_at: Option<DateTime<Utc>>,
}

impl Checks {
    /// `running` says whether this process is at the check that began.
    fn due(&self, now: DateTime<Utc>, running: bool) -> bool {
        match (self.started_at, self.failed_at, self.checked_at) {
            (Some(_), _, _) => !running,
            (None, Some(failed), _) => now - failed >= RETRY,
            (None, None, Some(checked)) => now - checked >= PERIOD,
            (None, None, None) => true,
        }
    }

    fn state(&self, now: DateTime<Utc>, running: bool) -> FeedState {
        let interrupted = self.started_at.is_some() && !running;
        match self.checked_at {
            Some(checked)
                if self.failed_at.is_none() && !interrupted && now - checked < EXPIRES =>
            {
                FeedState::Current
            }
            _ => FeedState::Stale,
        }
    }
}

/// The check that this process is at. It ends also when the refresh is dropped or panics.
struct Running<'a>(&'a Mutex<Option<Ecosystem>>);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// The copies in one folder.
pub struct Store {
    folder: PathBuf,
    origin: String,
    /// Held while a check changes its file.
    checks: Mutex<()>,
    /// Held by the one refresh that runs.
    refreshing: tokio::sync::Mutex<()>,
    /// The feed whose check this process is at.
    running: Mutex<Option<Ecosystem>>,
}

impl Store {
    /// The copies in `folder`, which need not exist, of the feeds under `origin`.
    #[must_use]
    pub fn at(folder: PathBuf, origin: &str) -> Self {
        Self {
            folder,
            origin: origin.trim_end_matches('/').to_owned(),
            checks: Mutex::new(()),
            refreshing: tokio::sync::Mutex::new(()),
            running: Mutex::new(None),
        }
    }

    /// How the feed of every ecosystem is at `now`.
    pub fn feeds(&self, now: DateTime<Utc>) -> Vec<Feed> {
        let checks = self.checks();
        Ecosystem::ALL
            .into_iter()
            .map(|ecosystem| self.feed(ecosystem, self.header(ecosystem).as_ref(), &checks, now))
            .collect()
    }

    /// Whether [`Self::refresh`] has something to do at `now`.
    pub fn due(&self, now: DateTime<Utc>) -> bool {
        self.refreshing.try_lock().is_ok() && !self.overdue(now).is_empty()
    }

    /// Checks every feed that is due at `now`, one after the other. Nothing happens while another refresh runs.
    pub async fn refresh(&self, now: DateTime<Utc>) {
        let Ok(_running) = self.refreshing.try_lock() else {
            return;
        };
        for ecosystem in self.overdue(now) {
            // Nobody would know of a check that is not on record when it is interrupted.
            let running = match self.begin(ecosystem, now) {
                Ok(running) => running,
                Err(error) => {
                    tracing::warn!(%error, "the check of an advisory feed could not begin");
                    continue;
                }
            };
            let done = self.check(ecosystem).await;
            if let Err(error) = &done {
                // A feed's own error can hold nothing about this fleet: the request had nothing about it either.
                tracing::warn!(
                    feed = catalog::osv_name(ecosystem),
                    %error,
                    "an advisory feed could not be refreshed; the last good copy stays"
                );
            }
            if let Err(error) = self.record(ecosystem, done.is_ok(), now) {
                tracing::warn!(%error, "the check of an advisory feed could not be recorded");
            }
            drop(running);
        }
    }

    /// What the copies say about each package of `query` at `now`.
    ///
    /// # Errors
    /// `metrics.advisories_failed` when a copy cannot be read. It names no package.
    pub fn answer(&self, query: &Query, now: DateTime<Utc>) -> Result<Reply, String> {
        self.look_up(&query.packages, now).map_err(|error| {
            format!(
                "metrics.advisories_failed: the advisories on this node cannot be used: {error}"
            )
        })
    }

    fn look_up(&self, packages: &[Package], now: DateTime<Utc>) -> io::Result<Reply> {
        let checks = self.checks();
        let mut feeds = Vec::new();
        let mut found = vec![Match::default(); packages.len()];
        for ecosystem in Ecosystem::ALL {
            let (indices, asked): (Vec<_>, Vec<_>) = packages
                .iter()
                .enumerate()
                .filter(|(_, package)| package.ecosystem == ecosystem)
                .unzip();
            if asked.is_empty() {
                continue;
            }
            let copy = catalog::open(&self.path(ecosystem), &self.source(ecosystem))?;
            let (header, lines) = copy.unzip();
            let feed = self.feed(ecosystem, header.as_ref(), &checks, now);
            if let Some(lines) = lines {
                for (index, mut known) in indices
                    .into_iter()
                    .zip(catalog::matches(ecosystem, lines, &asked)?)
                {
                    // Newer advisories may be missing, so only what is found is known.
                    if feed.state != FeedState::Current {
                        known.advisory_ids = known.advisory_ids.filter(|ids| !ids.is_empty());
                    }
                    found[index] = known;
                }
            }
            feeds.push(feed);
        }
        Ok(Reply {
            feeds,
            packages: found,
        })
    }

    fn feed(
        &self,
        ecosystem: Ecosystem,
        header: Option<&Header>,
        checks: &BTreeMap<String, Checks>,
        now: DateTime<Utc>,
    ) -> Feed {
        let checks = self.of(checks, ecosystem);
        let running = self.running(ecosystem);
        Feed {
            ecosystem,
            state: header.map_or(FeedState::Missing, |_| checks.state(now, running)),
            source: self.source(ecosystem),
            revision: header.map(|header| header.origin.revision.clone()),
            published_at: header.and_then(|header| header.origin.published_at),
            checked_at: header.and(checks.checked_at),
            databases: header.map_or_else(Vec::new, |header| header.databases.clone()),
        }
    }

    fn overdue(&self, now: DateTime<Utc>) -> Vec<Ecosystem> {
        let checks = self.checks();
        Ecosystem::ALL
            .into_iter()
            .filter(|ecosystem| {
                let checks = self.of(&checks, *ecosystem);
                // Without a copy there is nothing that an earlier check confirmed.
                checks.due(now, self.running(*ecosystem))
                    || (checks.failed_at.is_none() && self.header(*ecosystem).is_none())
            })
            .collect()
    }

    /// Gets the published archive of `ecosystem`, unless the copy is made from it.
    async fn check(&self, ecosystem: Ecosystem) -> io::Result<()> {
        let client = orbit_http::hardened_client(CONNECT, READ)
            .user_agent("orbit-agent")
            .timeout(DOWNLOAD)
            .build()
            .map_err(io::Error::other)?;
        let mut request = client.get(self.source(ecosystem));
        if let Some(etag) = self.header(ecosystem).and_then(|header| header.origin.etag) {
            request = request.header(header::IF_NONE_MATCH, etag);
        }
        let mut answer = request.send().await.map_err(io::Error::other)?;
        match answer.status() {
            StatusCode::NOT_MODIFIED => return Ok(()),
            StatusCode::OK => {}
            status => return Err(io::Error::other(format!("the server answered {status}"))),
        }
        let text = |name| {
            let value = answer.headers().get(name)?;
            value.to_str().ok().map(str::to_owned)
        };
        let etag = text(header::ETAG);
        let published_at = text(header::LAST_MODIFIED)
            .and_then(|at| DateTime::parse_from_rfc2822(&at).ok())
            .map(|at| at.to_utc());

        std::fs::create_dir_all(&self.folder)?;
        // It has no name, so nothing stays of it when the agent stops here.
        let mut archive = tempfile::tempfile_in(&self.folder)?;
        let mut digest = Sha256::new();
        let mut size = 0;
        while let Some(chunk) = answer.chunk().await.map_err(io::Error::other)? {
            size += chunk.len() as u64;
            if size > MAX_ARCHIVE {
                return Err(io::Error::other("the archive is larger than expected"));
            }
            digest.update(&chunk);
            archive.write_all(&chunk)?;
        }
        archive.rewind()?;
        let revision = format!("{:x}", digest.finalize());
        let path = self.path(ecosystem);
        let origin = catalog::Origin {
            source: self.source(ecosystem),
            etag,
            revision,
            published_at,
        };
        tokio::task::spawn_blocking(move || {
            let lines = catalog::import(ecosystem, archive, origin)?;
            publish_file(&path, &lines, MODE)
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Records that a check of `ecosystem` begins at `now`, before anybody is asked.
    fn begin(&self, ecosystem: Ecosystem, now: DateTime<Utc>) -> io::Result<Running<'_>> {
        self.change(ecosystem, |checks| {
            // One that was interrupted counts as failed until there is a good one.
            checks.failed_at = checks.started_at.or(checks.failed_at);
            checks.started_at = Some(now);
        })?;
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        *running = Some(ecosystem);
        Ok(Running(&self.running))
    }

    /// Records how the check of `ecosystem` that began at `now` went.
    fn record(&self, ecosystem: Ecosystem, succeeded: bool, now: DateTime<Utc>) -> io::Result<()> {
        self.change(ecosystem, |checks| {
            checks.started_at = None;
            if succeeded {
                checks.checked_at = Some(now);
                checks.failed_at = None;
            } else {
                checks.failed_at = Some(now);
            }
        })
    }

    fn change(&self, ecosystem: Ecosystem, run: impl FnOnce(&mut Checks)) -> io::Result<()> {
        let _held = self.checks.lock().unwrap_or_else(PoisonError::into_inner);
        let mut all = self.checks();
        let mut checks = self.of(&all, ecosystem);
        run(&mut checks);
        all.insert(name(ecosystem), checks);
        publish_file(&self.checks_path(), &serde_json::to_vec(&all)?, MODE)
    }

    fn running(&self, ecosystem: Ecosystem) -> bool {
        let running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        *running == Some(ecosystem)
    }

    /// The checks of `ecosystem` at the address of now.
    fn of(&self, all: &BTreeMap<String, Checks>, ecosystem: Ecosystem) -> Checks {
        let source = self.source(ecosystem);
        let known = all.get(&name(ecosystem));
        known
            .filter(|checks| checks.source == source)
            .cloned()
            .unwrap_or_else(|| Checks {
                source,
                ..Checks::default()
            })
    }

    /// Without a file that can be read, no copy counts as checked.
    fn checks(&self) -> BTreeMap<String, Checks> {
        File::open(self.checks_path())
            .ok()
            .and_then(|file| serde_json::from_reader(io::BufReader::new(file)).ok())
            .unwrap_or_default()
    }

    fn header(&self, ecosystem: Ecosystem) -> Option<Header> {
        let opened = catalog::open(&self.path(ecosystem), &self.source(ecosystem));
        opened.ok().flatten().map(|(header, _)| header)
    }

    fn source(&self, ecosystem: Ecosystem) -> String {
        format!("{}/{}/all.zip", self.origin, catalog::osv_name(ecosystem))
    }

    fn path(&self, ecosystem: Ecosystem) -> PathBuf {
        self.folder.join(format!("{}.jsonl", name(ecosystem)))
    }

    fn checks_path(&self) -> PathBuf {
        self.folder.join("checks.json")
    }
}

fn name(ecosystem: Ecosystem) -> String {
    match ecosystem {
        Ecosystem::Composer => "composer",
        Ecosystem::Npm => "npm",
        Ecosystem::Cargo => "cargo",
    }
    .to_owned()
}

#[cfg(test)]
mod tests;
