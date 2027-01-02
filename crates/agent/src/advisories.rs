//! The public vulnerability advisories on the node that runs Metrics ([`orbit_proto::advisories`]).
//!
//! [`Store::refresh`] downloads every public catalog whole, and is the only part that talks to anybody outside the fleet. It knows
//! nothing about what is installed: the address, the headers and the time of a request are the same for every fleet.
//! [`Store::answer`] and [`Store::assess`] match packages in the copies and send nothing. What they were asked is neither kept nor
//! logged.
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
    advisories::{
        ASSESSMENT_BYTES, Assess, Assessment, Catalog, CatalogState, Feed, FeedState, Match, Query,
        Reply, Ruling, Verdict,
    },
    dependencies::{Ecosystem, Package},
};
use reqwest::{StatusCode, header};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use catalog::{Copy, Dates, Found, Header};

/// The public export of OSV, with one archive of every advisory for each ecosystem.
pub const ORIGIN: &str = "https://osv-vulnerabilities.storage.googleapis.com";
/// Canonical's own export, which is what OSV has of Ubuntu in a tenth of the size.
const UBUNTU: &str = "https://security-metadata.canonical.com/osv/osv-all.tar.xz";
const KNOWN_EXPLOITED: &str =
    "https://www.cisa.gov/sites/default/files/feeds/known_exploited_vulnerabilities.json";

/// A copy is checked every six hours. That is a clock of its own: no read of a Project or an Instance moves it.
const PERIOD: TimeDelta = TimeDelta::hours(6);
/// What is known to be exploited is checked every hour. It is small, and nobody waits for it longer than that.
const EXPLOITED_PERIOD: TimeDelta = TimeDelta::hours(1);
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
    fn due(&self, now: DateTime<Utc>, running: bool, period: TimeDelta) -> bool {
        match (self.started_at, self.failed_at, self.checked_at) {
            (Some(_), _, _) => !running,
            (None, Some(failed), _) => now - failed >= RETRY,
            (None, None, Some(checked)) => now - checked >= period,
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
struct Running<'a>(&'a Mutex<Option<Catalog>>);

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
    running: Mutex<Option<Catalog>>,
}

impl Store {
    /// The copies in `folder`, which need not exist, of the feeds under `origin`. At any other than [`ORIGIN`] those of Ubuntu and
    /// of what is exploited are there too.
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
            .map(|ecosystem| {
                let header = self.header(ecosystem.into());
                self.feed(ecosystem, header.as_ref(), &checks, now)
            })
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
        for catalog in self.overdue(now) {
            // Nobody would know of a check that is not on record when it is interrupted.
            let running = match self.begin(catalog, now) {
                Ok(running) => running,
                Err(error) => {
                    tracing::warn!(%error, "the check of an advisory feed could not begin");
                    continue;
                }
            };
            let done = self.check(catalog).await;
            if let Err(error) = &done {
                // A feed's own error can hold nothing about this fleet: the request had nothing about it either.
                tracing::warn!(
                    feed = catalog::osv_name(catalog),
                    %error,
                    "an advisory feed could not be refreshed; the last good copy stays"
                );
            }
            if let Err(error) = self.record(catalog, done.is_ok(), now) {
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
            let mut copy = self.copy(ecosystem.into())?;
            let header = copy.as_ref().map(|copy| &copy.header);
            let feed = self.feed(ecosystem, header, &checks, now);
            if let Some(copy) = &mut copy {
                for (index, mut known) in indices.into_iter().zip(copy.matches(&asked)?) {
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

    /// Rules on each subject of `call` at `now`, as far as that fits in one answer.
    ///
    /// # Errors
    /// `metrics.advisories_failed` when a copy cannot be read. It names no package.
    pub fn assess(&self, call: &Assess, now: DateTime<Utc>) -> Result<Assessment, String> {
        self.rule(call, now).map_err(|error| {
            format!(
                "metrics.advisories_failed: the advisories on this node cannot be used: {error}"
            )
        })
    }

    fn rule(&self, call: &Assess, now: DateTime<Utc>) -> io::Result<Assessment> {
        let checks = self.checks();
        let mut catalogs = Vec::new();
        let mut copies = BTreeMap::new();
        let mut exploited = Dates::new();
        let mut comparable = vec![false; call.subjects.len()];
        let mut found: BTreeMap<(usize, String), Option<Found>> = BTreeMap::new();
        for catalog in Catalog::ALL {
            let copy = self.copy(catalog)?;
            let header = copy.as_ref().map(|copy| &copy.header);
            catalogs.push(self.state(catalog, header, &checks, now));
            let Some(mut copy) = copy.filter(|_| !call.subjects.is_empty()) else {
                continue;
            };
            if catalog == Catalog::KnownExploited {
                exploited = copy.dates()?;
                continue;
            }
            let mut rulings = BTreeMap::new();
            copy.rule(call, &mut comparable, &mut rulings)?;
            found.extend(rulings.into_iter().map(|(of, found)| (of, Some(found))));
            copies.insert(catalog, copy);
        }
        for (index, subject) in call.subjects.iter().enumerate() {
            for id in &subject.ids {
                found.entry((index, id.clone())).or_insert(None);
            }
        }
        let mut rulings = Vec::new();
        let mut size = 0;
        let mut found = found.into_iter().skip(call.skip).peekable();
        while let Some(((subject, id), found)) =
            found.next_if(|_| rulings.is_empty() || size < ASSESSMENT_BYTES)
        {
            let copy = copies.get_mut(&call.subjects[subject].catalog);
            let ruling = match found.zip(copy) {
                Some((found, copy)) => copy.record(subject, found, &exploited)?,
                None => Ruling {
                    subject,
                    id,
                    verdict: if comparable[subject] {
                        Verdict::Unlisted
                    } else {
                        Verdict::Unknown
                    },
                    fixed_version: None,
                    record: None,
                },
            };
            size += serde_json::to_vec(&ruling)?.len();
            rulings.push(ruling);
        }
        Ok(Assessment {
            catalogs,
            comparable,
            rulings,
            more: found.peek().is_some(),
        })
    }

    fn feed(
        &self,
        ecosystem: Ecosystem,
        header: Option<&Header>,
        checks: &BTreeMap<String, Checks>,
        now: DateTime<Utc>,
    ) -> Feed {
        let state = self.state(ecosystem.into(), header, checks, now);
        Feed {
            ecosystem,
            state: state.state,
            source: state.source,
            revision: state.revision,
            published_at: state.published_at,
            checked_at: state.checked_at,
            databases: header.map_or_else(Vec::new, |header| header.databases.clone()),
        }
    }

    fn state(
        &self,
        catalog: Catalog,
        header: Option<&Header>,
        checks: &BTreeMap<String, Checks>,
        now: DateTime<Utc>,
    ) -> CatalogState {
        let checks = self.of(checks, catalog);
        let running = self.running(catalog);
        CatalogState {
            catalog,
            state: header.map_or(FeedState::Missing, |_| checks.state(now, running)),
            source: self.source(catalog),
            revision: header.map(|header| header.origin.revision.clone()),
            published_at: header.and_then(|header| header.origin.published_at),
            checked_at: header.and(checks.checked_at),
        }
    }

    fn overdue(&self, now: DateTime<Utc>) -> Vec<Catalog> {
        let checks = self.checks();
        Catalog::ALL
            .into_iter()
            .filter(|catalog| {
                let checks = self.of(&checks, *catalog);
                // Without a copy there is nothing that an earlier check confirmed.
                checks.due(now, self.running(*catalog), period(*catalog))
                    || (checks.failed_at.is_none() && self.header(*catalog).is_none())
            })
            .collect()
    }

    /// Gets the published archive of `catalog`, unless the copy is made from it.
    async fn check(&self, catalog: Catalog) -> io::Result<()> {
        let client = orbit_http::hardened_client(CONNECT, READ)
            .user_agent("orbit-agent")
            .timeout(DOWNLOAD)
            .build()
            .map_err(io::Error::other)?;
        let mut request = client.get(self.source(catalog));
        if let Some(etag) = self.header(catalog).and_then(|header| header.origin.etag) {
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
        let path = self.path(catalog);
        let origin = catalog::Origin {
            source: self.source(catalog),
            etag,
            revision,
            published_at,
        };
        tokio::task::spawn_blocking(move || {
            let lines = catalog::import(catalog, archive, origin)?;
            publish_file(&path, &lines, MODE)
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Records that a check of `catalog` begins at `now`, before anybody is asked.
    fn begin(&self, catalog: Catalog, now: DateTime<Utc>) -> io::Result<Running<'_>> {
        self.change(catalog, |checks| {
            // One that was interrupted counts as failed until there is a good one.
            checks.failed_at = checks.started_at.or(checks.failed_at);
            checks.started_at = Some(now);
        })?;
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        *running = Some(catalog);
        Ok(Running(&self.running))
    }

    /// Records how the check of `catalog` that began at `now` went.
    fn record(&self, catalog: Catalog, succeeded: bool, now: DateTime<Utc>) -> io::Result<()> {
        self.change(catalog, |checks| {
            checks.started_at = None;
            if succeeded {
                checks.checked_at = Some(now);
                checks.failed_at = None;
            } else {
                checks.failed_at = Some(now);
            }
        })
    }

    fn change(&self, catalog: Catalog, run: impl FnOnce(&mut Checks)) -> io::Result<()> {
        let _held = self.checks.lock().unwrap_or_else(PoisonError::into_inner);
        let mut all = self.checks();
        let mut checks = self.of(&all, catalog);
        run(&mut checks);
        all.insert(name(catalog), checks);
        publish_file(&self.checks_path(), &serde_json::to_vec(&all)?, MODE)
    }

    fn running(&self, catalog: Catalog) -> bool {
        let running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        *running == Some(catalog)
    }

    /// The checks of `catalog` at the address of now.
    fn of(&self, all: &BTreeMap<String, Checks>, catalog: Catalog) -> Checks {
        let source = self.source(catalog);
        let known = all.get(&name(catalog));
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

    fn header(&self, catalog: Catalog) -> Option<Header> {
        let opened = self.copy(catalog);
        opened.ok().flatten().map(|copy| copy.header)
    }

    fn copy(&self, catalog: Catalog) -> io::Result<Option<Copy>> {
        Copy::open(catalog, &self.path(catalog), &self.source(catalog))
    }

    fn source(&self, catalog: Catalog) -> String {
        let public = self.origin == ORIGIN;
        match catalog {
            Catalog::Ubuntu if public => UBUNTU.to_owned(),
            Catalog::Ubuntu => format!("{}/Ubuntu/osv-all.tar.xz", self.origin),
            Catalog::KnownExploited if public => KNOWN_EXPLOITED.to_owned(),
            Catalog::KnownExploited => {
                format!("{}/known_exploited_vulnerabilities.json", self.origin)
            }
            _ => format!("{}/{}/all.zip", self.origin, catalog::osv_name(catalog)),
        }
    }

    fn path(&self, catalog: Catalog) -> PathBuf {
        self.folder.join(format!("{}.jsonl", name(catalog)))
    }

    fn checks_path(&self) -> PathBuf {
        self.folder.join("checks.json")
    }
}

fn period(catalog: Catalog) -> TimeDelta {
    match catalog {
        Catalog::KnownExploited => EXPLOITED_PERIOD,
        _ => PERIOD,
    }
}

fn name(catalog: Catalog) -> String {
    match catalog {
        Catalog::Composer => "composer",
        Catalog::Npm => "npm",
        Catalog::Cargo => "cargo",
        Catalog::Debian => "debian",
        Catalog::Ubuntu => "ubuntu",
        Catalog::KnownExploited => "known-exploited",
    }
    .to_owned()
}

#[cfg(test)]
mod tests;
