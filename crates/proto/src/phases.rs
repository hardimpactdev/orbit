//! What an Operation's phases took, as `operations.result.phases` keeps them: `{"state": "done"|"skipped"|"failed",
//! "seconds": <tenths>, "ms": <whole milliseconds>}` by phase name. The Hub and the agent record them the same way.

use std::{
    future::Future,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Done,
    Skipped,
    Failed,
}

impl State {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }

    fn of<T, E>(result: &Result<T, E>) -> Self {
        if result.is_ok() {
            Self::Done
        } else {
            Self::Failed
        }
    }
}

#[must_use]
pub fn millis(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

/// Milliseconds as seconds, to the nearest tenth.
#[must_use]
pub fn seconds(ms: u64) -> f64 {
    (Duration::from_millis(ms).as_secs_f64() * 10.0).round() / 10.0
}

/// One phase's entry.
#[must_use]
pub fn entry(state: State, elapsed: Duration) -> Value {
    let ms = millis(elapsed);
    json!({"state": state.as_str(), "seconds": seconds(ms), "ms": ms})
}

/// What `entry` took. An entry of a peer or a step row from before `ms` has only its `seconds`.
#[must_use]
pub fn entry_ms(entry: &Value) -> u64 {
    entry["ms"].as_u64().unwrap_or_else(|| {
        entry["seconds"]
            .as_f64()
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .map_or(0, millis)
    })
}

/// Gives every timed entry of `phases` its `ms`: one from before `ms` gets its `seconds` in milliseconds, and a measured
/// `ms` stays. A split release's `web` and `worker` hold phases of their own, which are completed too.
pub fn complete(phases: &mut Value) {
    for entry in phases.as_object_mut().into_iter().flat_map(Map::values_mut) {
        complete_entry(entry);
    }
}

fn complete_entry(entry: &mut Value) {
    if !entry["seconds"].is_number() {
        complete(entry);
    } else if !entry["ms"].is_u64() {
        entry["ms"] = json!(entry_ms(entry));
    }
}

/// What all entries of `phases` took together; 0 when a peer sent none.
#[must_use]
pub fn total_ms(phases: &Value) -> u64 {
    phases
        .as_object()
        .into_iter()
        .flat_map(Map::values)
        .map(entry_ms)
        .fold(0, u64::saturating_add)
}

/// The phases recorded so far. It is shared by reference, so nested work and closures record into the same one.
#[derive(Debug, Default)]
pub struct Phases(Mutex<Map<String, Value>>);

impl Phases {
    fn entries(&self) -> MutexGuard<'_, Map<String, Value>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn record(&self, name: &str, state: State, elapsed: Duration) {
        self.insert(name, entry(state, elapsed));
    }

    /// Records an entry made with [`entry`], which may carry more members.
    pub fn insert(&self, name: &str, entry: Value) {
        self.entries().insert(name.to_owned(), entry);
    }

    /// Takes over a peer's phases, [`complete`]d. A name already recorded here keeps its entry.
    pub fn merge(&self, phases: &Value) {
        let mut entries = self.entries();
        for (name, entry) in phases.as_object().into_iter().flatten() {
            entries.entry(name).or_insert_with(|| {
                let mut entry = entry.clone();
                complete_entry(&mut entry);
                entry
            });
        }
    }

    /// Runs work that cannot fail as phase `name`.
    pub fn time<T>(&self, name: &str, work: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let result = work();
        self.record(name, State::Done, start.elapsed());
        result
    }

    /// Runs `work` as phase `name`: `done`, or `failed` when it answers an error.
    ///
    /// # Errors
    ///
    /// The error of `work`.
    pub fn run<T, E>(&self, name: &str, work: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let start = Instant::now();
        let result = work();
        self.record(name, State::of(&result), start.elapsed());
        result
    }

    /// [`Self::run`] for a future.
    ///
    /// # Errors
    ///
    /// The error of `work`.
    pub async fn run_async<T, E>(
        &self,
        name: &str,
        work: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        let start = Instant::now();
        let result = work.await;
        self.record(name, State::of(&result), start.elapsed());
        result
    }

    #[must_use]
    pub fn to_value(&self) -> Value {
        Value::Object(self.entries().clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_keeps_tenths_and_adds_whole_milliseconds() {
        assert_eq!(
            entry(State::Done, Duration::from_micros(1_260_900)),
            json!({"state": "done", "seconds": 1.3, "ms": 1260})
        );
        assert_eq!(entry(State::Skipped, Duration::ZERO)["state"], "skipped");
    }

    #[test]
    fn totals_read_older_entries_and_absent_phases() {
        let mixed = json!({"a": {"state": "done", "seconds": 0.1, "ms": 149},
            "old": {"state": "done", "seconds": 2.5}, "odd": {"state": "done"}});
        assert_eq!(total_ms(&mixed), 2649);
        for absent in [Value::Null, json!({}), json!({"a": {"seconds": -1.0}})] {
            assert_eq!(total_ms(&absent), 0);
        }
    }

    #[test]
    fn completing_adds_ms_to_older_entries_only() {
        let mut phases = json!({
            "old": {"state": "failed", "seconds": 60.5, "copied": false},
            "new": {"state": "done", "seconds": 0.2, "ms": 213},
            "web": {"build": {"state": "done", "seconds": 1.3}},
            "untimed": {"state": "done"},
        });
        complete(&mut phases);
        assert_eq!(
            phases,
            json!({
                "old": {"state": "failed", "seconds": 60.5, "copied": false, "ms": 60_500},
                "new": {"state": "done", "seconds": 0.2, "ms": 213},
                "web": {"build": {"state": "done", "seconds": 1.3, "ms": 1300}},
                "untimed": {"state": "done"},
            })
        );
        for mut absent in [Value::Null, json!([]), json!("odd")] {
            let before = absent.clone();
            complete(&mut absent);
            assert_eq!(absent, before);
        }
    }

    #[test]
    fn a_failed_phase_is_recorded_and_a_merge_never_replaces_an_entry() {
        let phases = Phases::default();
        phases.run("own", || Err::<(), _>("broke")).unwrap_err();
        phases.merge(&json!({"own": {"state": "done"}, "peer": {"state": "done"}}));
        phases.merge(&Value::Null);
        let value = phases.to_value();
        assert_eq!(value["own"]["state"], "failed");
        assert!(value["own"]["ms"].is_u64());
        assert_eq!(value["peer"], json!({"state": "done"}));
    }
}
