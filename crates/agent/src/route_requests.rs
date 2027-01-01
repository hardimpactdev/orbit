//! The requests that visitors make to the Routes of this machine, counted by Route ID for the host exporter.
//!
//! Caddy counts by host and forgets everything when its configuration changes. Every look at its counters ([`RouteRequests::look`])
//! adds what is new to a ledger by Route, so a Route goes on under another domain and a domain that goes to another Route brings
//! nothing along. Only Routes that visitors reach here first are in it ([`orbit_caddy::State::visited`]). The ledger is on disk, with
//! what was seen last, so an agent that starts again goes on where it stopped.
//!
//! Idle sleep reads the same counters. Its looks are these looks, and one more a minute keeps what a change of Caddy's configuration
//! can lose at that.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use orbit_caddy::{
    Caddy, State,
    metrics::{self, Answers},
};
use serde::{Deserialize, Serialize};

use crate::executor::roles;

const EVERY: Duration = Duration::from_secs(60);
/// How long Caddy may take to say what it counted.
const ANSWER: Duration = Duration::from_secs(5);
/// For how many seconds a Route that is new here shows zero. Prometheus has to see a counter begin to know its first requests.
const BEGIN: i64 = 120;
/// For how many seconds a Route that left still shows what it had, so that the last of it is scraped.
const LEFT: i64 = 600;

/// What one Route had here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Tally {
    total: Answers,
    /// When it came, in seconds.
    since: i64,
    /// When it left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    left: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Ledger {
    /// When Caddy loaded the configuration that [`Self::seen`] is of, as it says it. `None` before the first look.
    loaded: Option<String>,
    /// What Caddy had counted at the last look, by server and host.
    seen: BTreeMap<String, Answers>,
    routes: BTreeMap<i64, Tally>,
}

impl Ledger {
    /// Adds what Caddy counted since the last look, as `text` has it, for the Routes that `state` serves to visitors.
    fn count(&mut self, state: &State, text: &str, now: i64) {
        let found = metrics::sites(text);
        let loaded = found.loaded.unwrap_or_default();
        let first = self.loaded.is_none();
        let same = self.loaded.as_ref() == Some(&loaded);
        let mut seen = BTreeMap::new();
        let mut here = BTreeMap::<i64, Answers>::new();
        for visited in state.visited() {
            let own = here.entry(visited.route).or_default();
            for server in visited.servers {
                let place = format!("{server} {}", visited.host);
                let counted = found.counts.get(&place).copied().unwrap_or_default();
                let new = match self.seen.get(&place) {
                    Some(before) if same && counted.requests >= before.requests => Answers {
                        requests: counted.requests - before.requests,
                        failures: counted.failures.saturating_sub(before.failures),
                    },
                    // Nobody knows when these were: the Route was not counted until now, and Caddy did not begin again.
                    None if same || first => Answers::default(),
                    _ => counted,
                };
                own.add(new);
                seen.insert(place, counted);
            }
        }
        for (id, new) in &here {
            let tally = self.routes.entry(*id).or_insert(Tally {
                total: Answers::default(),
                since: now,
                left: None,
            });
            tally.total.add(*new);
            tally.left = None;
        }
        self.routes.retain(|id, tally| {
            here.contains_key(id) || now - *tally.left.get_or_insert(now) < LEFT
        });
        (self.loaded, self.seen) = (Some(loaded), seen);
    }

    fn render(&self, now: i64) -> String {
        let mut out = String::new();
        let values: [(&str, fn(Answers) -> u64); 2] = [
            ("requests", |all| all.requests),
            ("failures", |all| all.failures),
        ];
        for (name, value) in values {
            if !self.routes.is_empty() {
                writeln!(out, "# TYPE orbit_route_{name}_total counter").expect("write to string");
            }
            for (id, tally) in &self.routes {
                let shown = if now - tally.since < BEGIN {
                    0
                } else {
                    value(tally.total)
                };
                writeln!(out, "orbit_route_{name}_total{{route=\"{id}\"}} {shown}")
                    .expect("write to string");
            }
        }
        out
    }
}

/// Where the ledger and what the exporter shows of it are.
#[derive(Debug, Clone)]
struct Files {
    ledger: PathBuf,
    shown: PathBuf,
}

/// The ledger of this machine.
#[derive(Debug, Default)]
pub struct RouteRequests {
    /// None where nothing is counted, as in a test of something else.
    files: Option<Files>,
    /// One look at a time: an older one never comes after a newer one.
    turn: tokio::sync::Mutex<()>,
    ledger: Mutex<Option<Ledger>>,
}

impl RouteRequests {
    pub fn new(settings: &roles::Settings) -> Self {
        let shown = format!("{}-routes.prom", settings.prefix);
        Self::at(
            Path::new(&settings.state).join("route-requests.json"),
            Path::new(crate::site_metrics::DIRECTORY).join(shown),
        )
    }

    fn at(ledger: PathBuf, shown: PathBuf) -> Self {
        Self {
            files: Some(Files { ledger, shown }),
            ..Self::default()
        }
    }

    /// Reads what Caddy counted and adds it to the ledger. Answers the state that Caddy has, and the requests by host for idle sleep.
    ///
    /// No change of the configuration comes between the two reads, so each host is the Route's that the state says.
    pub async fn look(
        self: &Arc<Self>,
        caddy: &Caddy,
    ) -> Result<(State, BTreeMap<String, u64>), String> {
        let _turn = self.turn.lock().await;
        let read = async {
            let held = caddy.hold().await?;
            let text = tokio::time::timeout(ANSWER, caddy.admin().metrics()).await;
            let text = text.map_err(|error| error.to_string())?;
            let text = text.map_err(|error| error.to_string())?;
            Ok::<_, String>((held.state().clone(), text))
        };
        let (state, text) = match read.await {
            Ok(read) => read,
            Err(error) => {
                // What is not looked at is not measured.
                self.withdraw();
                return Err(error);
            }
        };
        let counts = metrics::requests_per_host(&text);
        let (own, serving) = (Arc::clone(self), state.clone());
        let now = chrono::Utc::now().timestamp();
        let recorded = tokio::task::spawn_blocking(move || own.record(&serving, &text, now));
        if let Err(error) = recorded.await.map_err(std::io::Error::other).flatten() {
            tracing::warn!(%error, "could not record the requests to Routes");
        }
        Ok((state, counts))
    }

    /// Without the listener for Metrics nobody reads the counts, so none are kept.
    fn record(&self, state: &State, text: &str, now: i64) -> std::io::Result<()> {
        let Some(files) = &self.files else {
            return Ok(());
        };
        let mut held = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
        if state.metrics_listener.is_none() || !files.shown.parent().is_some_and(Path::is_dir) {
            *held = Some(Ledger::default());
            remove(&files.ledger)?;
            return remove(&files.shown);
        }
        let ledger = held.get_or_insert_with(|| stored(&files.ledger));
        let before = ledger.clone();
        ledger.count(state, text, now);
        // First what was counted: shown and then forgotten, it would count again.
        if *ledger != before {
            let text = serde_json::to_vec(ledger).map_err(std::io::Error::other)?;
            orbit_atomic_file::publish_file(&files.ledger, &text, 0o600)?;
        }
        let shown = ledger.render(now);
        if shown.is_empty() {
            return remove(&files.shown);
        }
        orbit_atomic_file::publish_file_if_changed(&files.shown, shown.as_bytes(), 0o644).map(drop)
    }

    /// Shows nothing while nobody looks. The ledger stays.
    pub fn withdraw(&self) {
        if let Some(files) = &self.files
            && let Err(error) = remove(&files.shown)
        {
            tracing::warn!(%error, "could not withdraw the requests to Routes");
        }
    }

    /// Looks once a minute while Metrics reads this machine.
    pub async fn run(self: Arc<Self>, settings: roles::Settings) {
        let caddy = roles::caddy::node(&settings);
        let mut interval = tokio::time::interval(EVERY);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let listens = match caddy.hold().await {
                Ok(held) => held.state().metrics_listener.is_some(),
                Err(_) => continue,
            };
            let looked = if listens {
                self.look(caddy).await.map(drop)
            } else {
                let gone = self.record(&State::default(), "", 0);
                gone.map_err(|error| error.to_string())
            };
            if let Err(error) = looked {
                tracing::warn!(%error, "could not look at the requests to Routes");
            }
        }
    }
}

/// The ledger in `path`, or a new one.
fn stored(path: &Path) -> Ledger {
    let read = match std::fs::read(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ledger::default(),
        read => read,
    };
    let ledger = read.and_then(|text| serde_json::from_slice(&text).map_err(Into::into));
    ledger.unwrap_or_else(|error| {
        tracing::warn!(%error, "the requests to Routes count anew");
        Ledger::default()
    })
}

fn remove(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests;
