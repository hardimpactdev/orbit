//! How often each Process was started again after it ended by itself, kept on disk as the requests to Routes are
//! ([`crate::route_requests`]).
//!
//! systemd and Docker count this too, but begin anew whenever Orbit starts the Process, its container is another one or the
//! machine starts. The ledger adds up what is new since the last look, so a start by Orbit adds nothing and takes nothing away.

use std::{collections::BTreeMap, fmt::Write as _, path::Path};

use orbit_proto::process_states::State;
use serde::{Deserialize, Serialize};

use super::Look;

/// For how many seconds a Process that is new here shows zero. Prometheus has to see a counter begin to know its first restarts.
const BEGIN: i64 = 120;
/// For how long a Process that no look sees keeps its count: it is removed, or its Instance sleeps.
const KEPT: i64 = 30 * DAY;
const DAY: i64 = 24 * 60 * 60;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Tally {
    /// A Process stays in one Instance, so what another one says of it is not true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    instance: Option<u64>,
    total: u64,
    /// What systemd or Docker had counted at the last look, and in which life ([`super::Seen::life`]).
    restarts: u64,
    life: String,
    /// When it came, in seconds.
    since: i64,
    /// When a look saw it last, to the day.
    seen: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    /// Whether there was a look before. Nobody knows when the restarts were that the first one finds.
    begun: bool,
    processes: BTreeMap<u64, Tally>,
}

impl Ledger {
    /// Adds the restarts since the last look. Answers whether anything is to be stored.
    pub fn count(&mut self, look: &Look, now: i64) -> bool {
        let before = self.clone();
        for seen in look.seen.values() {
            let (one, life) = (&seen.observed, &seen.life);
            let tally = self.processes.entry(one.process).or_insert_with(|| Tally {
                instance: one.instance,
                total: 0,
                restarts: if self.begun { 0 } else { one.restarts },
                life: life.clone(),
                since: now,
                seen: now,
            });
            if tally.instance != one.instance {
                continue;
            }
            let goes_on = tally.life == *life && one.restarts >= tally.restarts;
            let known = if goes_on { tally.restarts } else { 0 };
            tally.total = tally.total.saturating_add(one.restarts - known);
            tally.restarts = one.restarts;
            tally.life.clone_from(life);
            if now - tally.seen >= DAY {
                tally.seen = now;
            }
        }
        self.begun = true;
        self.processes.retain(|_, tally| now - tally.seen < KEPT);
        *self != before
    }

    /// What the exporter shows of the Processes that `look` saw.
    pub fn render(&self, look: &Look, now: i64) -> String {
        let seen = || {
            look.seen.values().filter_map(|seen| {
                let tally = self.processes.get(&seen.observed.process)?;
                (tally.instance == seen.observed.instance).then_some((&seen.observed, tally))
            })
        };
        let mut out = String::new();
        if seen().next().is_none() {
            return out;
        }
        out.push_str("# TYPE orbit_process_up gauge\n");
        for (one, _) in seen() {
            let up = u8::from(one.state == State::Running);
            writeln!(out, "orbit_process_up{{process=\"{}\"}} {up}", one.process)
                .expect("write to string");
        }
        out.push_str("# TYPE orbit_process_restarts_total counter\n");
        for (one, tally) in seen() {
            let shown = if now - tally.since < BEGIN {
                0
            } else {
                tally.total
            };
            writeln!(
                out,
                "orbit_process_restarts_total{{process=\"{}\"}} {shown}",
                one.process
            )
            .expect("write to string");
        }
        out
    }

    /// The ledger in `path`, or a new one.
    pub fn stored(path: &Path) -> Self {
        let read = match std::fs::read(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            read => read,
        };
        let ledger = read.and_then(|text| serde_json::from_slice(&text).map_err(Into::into));
        ledger.unwrap_or_else(|error| {
            tracing::warn!(%error, "the restarts of Processes count anew");
            Self::default()
        })
    }

    pub fn store(&self, path: &Path) -> std::io::Result<()> {
        let text = serde_json::to_vec(self).map_err(std::io::Error::other)?;
        orbit_atomic_file::publish_file(path, &text, 0o600)
    }
}
