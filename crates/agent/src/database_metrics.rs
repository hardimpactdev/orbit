//! How the managed database servers of this machine are used, measured once a minute for the host exporter.
//!
//! The Hub says which servers run here, by which IDs it knows them and their databases, and with what Orbit logs in there. The agent keeps
//! the login in memory and goes on with it while the Hub is away. Each round looks once at every server that runs
//! ([`orbit_agent_database::measure`]). One that is stopped, full or slow has no number in that minute. It is never started, and not
//! asked again before the next round.
//!
//! The servers say how many queries were slow in ways of their own, so the counters are the agent's. They are on disk with what each server
//! said last, and an agent that starts again goes on where it stopped. So are the sizes, which are read once an hour.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use futures::future::join_all;
use orbit_agent::Uplink;
use orbit_agent_database::{
    measure::{self, Fault, Look, Seen, Target},
    server::{self, Driver},
};
use orbit_proto::{
    ask,
    database_servers::{Database, Server, Servers, Size},
    seal::SealKey,
};
use serde::{Deserialize, Serialize};
use tokio_util::bytes::Bytes;
use zeroize::Zeroizing;

use crate::executor::roles;

const EVERY: Duration = Duration::from_secs(60);
/// How long the Hub may take to say what runs here.
const ANSWER: Duration = Duration::from_secs(10);
/// For how many seconds a server does not tell slow queries by database after one for which it did not say where it was. The numbers of the
/// databases could be too low then.
const UNPLACED: i64 = 24 * 3600;
/// After how many seconds the size of a database is read again. The rounds are not exactly a minute apart.
const SIZE_EVERY: i64 = 3600 - 30;
/// What is counted for no database that the Hub knows. No record has this ID.
const NONE: i64 = 0;

/// The slow queries of one database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Tally {
    total: u64,
    /// When it began at zero, in seconds.
    since: i64,
}

impl Counted {
    /// Whether the server tells at `now` in which database its slow queries were.
    fn places(&self, now: i64) -> bool {
        self.unplaced.is_none_or(|last| now - last >= UNPLACED)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Counted {
    databases: BTreeMap<i64, Tally>,
    seen: Option<Seen>,
    /// When the last slow query came for which the server did not say where it was, in seconds.
    unplaced: Option<i64>,
}

/// When the size of a database was last asked for, and what the server last said.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Sized {
    asked: i64,
    size: Option<Size>,
}

/// What stays over a restart of the agent, by the Hub's IDs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Ledger {
    servers: BTreeMap<i64, Counted>,
    sizes: BTreeMap<i64, Sized>,
}

/// A server that runs here, and what was seen of it in one round.
struct Measured<'a> {
    server: &'a Known,
    look: Look,
}

/// A server as the Hub describes it, with the login.
struct Known {
    id: i64,
    slug: String,
    databases: Vec<Database>,
    target: Arc<Target>,
}

impl Known {
    /// None for one that this agent cannot log in to. Its password is not said.
    fn open(server: Server, key: &SealKey) -> Option<Self> {
        let password = key.open_sealed(&server.sealed_password).ok()?;
        Some(Self {
            id: server.id,
            slug: server.slug,
            databases: server.databases,
            target: Arc::new(Target {
                driver: Driver::parse(&server.driver)?,
                address: server.address,
                port: server.port,
                password: Zeroizing::new(String::from_utf8(password).ok()?),
            }),
        })
    }
}

impl Ledger {
    /// The databases of `server` whose size is due, those that waited longest first. Valkey tells none.
    fn due(&self, server: &Known, now: i64) -> Vec<String> {
        if server.target.driver == Driver::Redis {
            return Vec::new();
        }
        let asked = |database: &Database| self.sizes.get(&database.id).map(|one| one.asked);
        let due = server.databases.iter();
        let mut due: Vec<_> = due
            .filter(|one| asked(one).is_none_or(|asked| now - asked >= SIZE_EVERY))
            .collect();
        due.sort_by_key(|one| asked(one));
        due.into_iter().map(|one| one.name.clone()).collect()
    }

    /// Keeps only what the Hub still has.
    fn retain(&mut self, servers: &[Known]) {
        let known: BTreeMap<i64, BTreeSet<i64>> = servers
            .iter()
            .map(|one| (one.id, one.databases.iter().map(|one| one.id).collect()))
            .collect();
        self.servers.retain(|id, counted| {
            let own = known.get(id);
            counted
                .databases
                .retain(|id, _| *id == NONE || own.is_some_and(|own| own.contains(id)));
            own.is_some()
        });
        self.sizes
            .retain(|id, _| known.values().any(|own| own.contains(id)));
    }

    /// Adds what one look found.
    fn add(
        &mut self,
        Measured { server, look }: &Measured<'_>,
        now: chrono::DateTime<chrono::Utc>,
    ) {
        let seconds = now.timestamp();
        if let Some(slow) = &look.slow {
            let counted = self.servers.entry(server.id).or_default();
            if slow.unplaced {
                counted.unplaced = Some(seconds);
            }
            // While no database shows its own, they are the server's alone, which has all of them in any case.
            let places = slow.by_database && counted.places(seconds);
            let named = server.databases.iter().filter(|_| slow.by_database);
            for id in named.map(|one| one.id).chain([NONE]) {
                counted.databases.entry(id).or_insert(Tally {
                    total: 0,
                    since: seconds,
                });
            }
            for (name, new) in &slow.new {
                let own = server.databases.iter().find(|one| one.name == *name);
                let id = own.filter(|_| places).map_or(NONE, |one| one.id);
                if let Some(tally) = counted.databases.get_mut(&id) {
                    tally.total += new;
                }
            }
            counted.seen = Some(slow.seen.clone());
        }
        for database in &server.databases {
            let Some(bytes) = look.sizes.get(&database.name) else {
                continue;
            };
            let kept = self.sizes.entry(database.id).or_insert(Sized {
                asked: seconds,
                size: None,
            });
            kept.asked = seconds;
            // What it said before stays, with the time at which it did.
            kept.size = bytes
                .map(|bytes| Size {
                    bytes,
                    observed_at: now,
                })
                .or(kept.size);
        }
    }

    /// What the exporter shows of the servers that were `measured` in this round, and of no other.
    fn render(&self, measured: &[Measured<'_>], now: i64) -> String {
        let (mut connections, mut limits) = (String::new(), String::new());
        let (mut queries, mut starts, mut sizes) = (String::new(), String::new(), String::new());
        for Measured { server, look } in measured {
            let id = server.id;
            let labels = |database: i64| match database {
                NONE => format!("server=\"{id}\""),
                database => format!("server=\"{id}\",database=\"{database}\""),
            };
            line(
                &mut connections,
                "connections",
                &labels(NONE),
                look.connections,
            );
            line(&mut limits, "connections_max", &labels(NONE), look.limit);
            // Without all that happened since the last look the number would say too little.
            let told = look.slow.as_ref().is_some_and(|slow| !slow.lost);
            let counted = self.servers.get(&id).filter(|_| told);
            // The one that counts what is in no database first: it says whether the server tells slow queries at all.
            let places = counted.is_some_and(|counted| counted.places(now));
            let tallies = counted.iter().flat_map(|counted| &counted.databases);
            for (database, tally) in tallies.filter(|(id, _)| places || **id == NONE) {
                let labels = labels(*database);
                line(&mut queries, "slow_queries_total", &labels, tally.total);
                // What a counter has when it is first scraped came since then.
                let since = u64::try_from(tally.since).unwrap_or(0);
                line(
                    &mut starts,
                    "slow_queries_start_timestamp_seconds",
                    &labels,
                    since,
                );
            }
            for database in &server.databases {
                let size = self.sizes.get(&database.id).and_then(|one| one.size);
                if let Some(size) = size {
                    line(&mut sizes, "size_bytes", &labels(database.id), size.bytes);
                }
            }
        }
        let families = [
            ("connections gauge", connections),
            ("connections_max gauge", limits),
            ("slow_queries_total counter", queries),
            ("slow_queries_start_timestamp_seconds gauge", starts),
            ("size_bytes gauge", sizes),
        ];
        let families = families.into_iter().filter(|(_, lines)| !lines.is_empty());
        families
            .map(|(family, lines)| format!("# TYPE orbit_database_{family}\n{lines}"))
            .collect()
    }

    /// Without what changes with every look and is not kept, or alone is no reason to write.
    fn facts(&self) -> Self {
        let mut facts = self.clone();
        for counted in facts.servers.values_mut() {
            if let Some(Seen::Pgsql { at, quick, .. }) = &mut counted.seen {
                *at = 0.0;
                quick.clear();
            }
        }
        facts
    }
}

fn line(out: &mut String, metric: &str, labels: &str, value: u64) {
    writeln!(out, "orbit_database_{metric}{{{labels}}} {value}").expect("write to string");
}

/// The servers of this machine and where what is measured of them goes.
struct Rounds {
    prefix: String,
    /// The servers that the Hub records active here.
    active: String,
    ledger_file: PathBuf,
    shown: PathBuf,
    known: Vec<Known>,
    ledger: Ledger,
    /// Why a server had no numbers in the last round. Each is logged once.
    faults: BTreeMap<i64, Fault>,
    /// Whether the Hub gave no answer in the last round, likewise.
    unheard: bool,
}

fn ledger_file(state: &str) -> PathBuf {
    Path::new(state).join("database-metrics.json")
}

fn shown(prefix: &str) -> PathBuf {
    Path::new(crate::site_metrics::DIRECTORY).join(format!("{prefix}-databases.prom"))
}

impl Rounds {
    fn new(prefix: &str, state: &str, shown: PathBuf) -> Self {
        let ledger_file = ledger_file(state);
        let ledger = stored(&ledger_file).unwrap_or_else(|error| {
            tracing::warn!(%error, "the slow queries of the database servers count anew");
            None
        });
        Self {
            prefix: prefix.to_owned(),
            active: server::active_servers_file(state),
            ledger: ledger.unwrap_or_default(),
            ledger_file,
            shown,
            known: Vec::new(),
            faults: BTreeMap::new(),
            unheard: false,
        }
    }

    /// Asks the Hub what runs here. Without an answer, what was known goes on.
    async fn ask(&mut self, uplink: &Uplink, key: &SealKey) {
        let answer = uplink.ask(ask::DATABASE_SERVERS, Bytes::new(), ANSWER);
        let answer = answer.await.map_err(|error| error.to_string());
        // The error could quote the answer.
        let malformed = |_| "the answer is malformed".to_owned();
        let answer = answer.and_then(|text| serde_json::from_slice(&text).map_err(malformed));
        match answer {
            Ok(Servers { servers }) => {
                self.unheard = false;
                let known = servers.into_iter().filter_map(|one| {
                    let id = one.id;
                    let known = Known::open(one, key);
                    if known.is_none() {
                        tracing::warn!(server = id, "there is no login to a database server");
                    }
                    known
                });
                self.known = known.collect();
                self.ledger.retain(&self.known);
            }
            Err(error) => {
                if !std::mem::replace(&mut self.unheard, true) {
                    tracing::warn!(%error, "the Hub does not say which database servers run here");
                }
            }
        }
    }

    /// One round: asks the Hub, looks at each server that runs, and shows what was found. Nothing is shown of a round that failed.
    async fn round(&mut self, uplink: &Uplink, key: &SealKey) -> Result<(), String> {
        let active = server::read_active(&self.active)?.unwrap_or_default();
        if active.is_empty() {
            self.known.clear();
            return remove(&self.shown).map_err(|error| error.to_string());
        }
        self.ask(uplink, key).await;
        let stopped = stopped(&self.prefix, active.clone()).await?;
        let now = chrono::Utc::now();
        let here = self.known.iter();
        let here = here.filter(|one| active.contains(&one.slug) && !stopped.contains(&one.slug));
        let looks = here.map(async |server| {
            let counted = self.ledger.servers.get(&server.id);
            let seen = counted.and_then(|counted| counted.seen.as_ref());
            let due = self.ledger.due(server, now.timestamp());
            (server, measure::look(&server.target, seen, due).await)
        });
        let (mut measured, mut faults) = (Vec::new(), BTreeMap::new());
        for (server, look) in join_all(looks).await {
            match look {
                Ok(look) => measured.push(Measured { server, look }),
                Err(fault) => {
                    if self.faults.get(&server.id) != Some(&fault) {
                        tracing::warn!(server = server.id, %fault, "a database server was not measured");
                    }
                    faults.insert(server.id, fault);
                }
            }
        }
        let before = self.ledger.facts();
        let mut ledger = self.ledger.clone();
        for one in &measured {
            ledger.add(one, now);
        }
        let text = ledger.render(&measured, now.timestamp());
        drop(measured);
        let changed = ledger.facts() != before || !self.ledger_file.exists();
        (self.ledger, self.faults) = (ledger, faults);
        self.publish(changed, &text)
            .map_err(|error| error.to_string())
    }

    fn publish(&self, changed: bool, text: &str) -> io::Result<()> {
        // First what was counted: shown and then forgotten, it would count again.
        if changed {
            let ledger = serde_json::to_vec(&self.ledger)?;
            orbit_atomic_file::publish_file(&self.ledger_file, &ledger, 0o600)?;
        }
        if text.is_empty() {
            return remove(&self.shown);
        }
        // The native exporter's package makes the folder. The one in Docker reads it too, and brings none.
        if let Some(folder) = self.shown.parent() {
            use std::os::unix::fs::DirBuilderExt as _;
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true).mode(0o755).create(folder)?;
        }
        orbit_atomic_file::publish_file_if_changed(&self.shown, text.as_bytes(), 0o644).map(drop)
    }
}

/// Those of `active` whose own container does not run. One without a container is not Orbit's to look into, and may run all the same.
async fn stopped(prefix: &str, active: BTreeSet<String>) -> Result<BTreeSet<String>, String> {
    let prefix = prefix.to_owned();
    let read = tokio::task::spawn_blocking(move || {
        server::server_containers(&server::Docker, &prefix, &active)
    });
    let containers = read.await.map_err(|error| error.to_string())??;
    let stopped = containers.into_iter().filter(|(_, one)| !one.running);
    Ok(stopped.map(|(slug, _)| slug).collect())
}

/// Measures until it is aborted.
pub async fn run(uplink: Uplink, settings: roles::Settings, key: Arc<SealKey>) {
    let shown = shown(&settings.prefix);
    let mut rounds = Rounds::new(&settings.prefix, &settings.state, shown);
    let mut interval = tokio::time::interval(EVERY);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        if let Err(error) = rounds.round(&uplink, &key).await {
            tracing::warn!(%error, "could not measure the database servers");
            withdraw(&settings);
        }
    }
}

/// Shows nothing while nobody measures. The ledger stays.
pub fn withdraw(settings: &roles::Settings) {
    if let Err(error) = remove(&shown(&settings.prefix)) {
        tracing::warn!(%error, "could not withdraw the metrics of the database servers");
    }
}

/// How large the databases on this machine are, as far as their servers said so. None before the first round.
pub fn sizes(state: &str) -> Option<BTreeMap<i64, Size>> {
    let ledger = stored(&ledger_file(state)).ok().flatten()?;
    let sizes = ledger.sizes.into_iter();
    Some(
        sizes
            .filter_map(|(id, one)| Some((id, one.size?)))
            .collect(),
    )
}

/// The ledger in `path`, if there is one.
fn stored(path: &Path) -> io::Result<Option<Ledger>> {
    match std::fs::read(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        read => Ok(Some(serde_json::from_slice(&read?)?)),
    }
}

fn remove(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests;
