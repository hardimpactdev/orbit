//! The Hub's short-lived pull request views. Readers of one view share one GitHub read, and a read that an eviction
//! overtook answers only the readers that already waited for it: no later reader finds it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;
use tokio::time::Instant;

use super::PrReadError;
use crate::db::pull_requests::Change;

/// How long a view answers later readers.
const TTL: Duration = Duration::from_secs(45);
/// The most views kept in RAM. Viewer overlays have their own room of this size, so they never push out a shared view.
const MAX: usize = 128;

/// One GitHub user, by a fingerprint of the token that reads for them. It never holds the token.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct Viewer([u8; 32]);

impl Viewer {
    pub(crate) fn of(token: &str) -> Self {
        Self(Sha256::digest(token.as_bytes()).into())
    }
}

/// One cached view of a pull request.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum View {
    Detail,
    Activity,
    /// One page of the pull request's own diff, or of one commit's.
    Diff {
        commit: Option<String>,
        page: u32,
    },
    /// What only one user may do with the pull request.
    DetailViewer(Viewer),
    /// The reactions of one user.
    ActivityViewer(Viewer),
}

impl View {
    fn is_overlay(&self) -> bool {
        matches!(self, Self::DetailViewer(_) | Self::ActivityViewer(_))
    }

    /// Whether `change` can alter this view. The diff of a named commit never changes.
    fn shows(&self, change: Change) -> bool {
        match self {
            Self::Detail => true,
            Self::Activity | Self::DetailViewer(_) | Self::ActivityViewer(_) => {
                change >= Change::Discussion
            }
            Self::Diff { commit, .. } => commit.is_none() && change >= Change::Revision,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    project_id: i64,
    number: i64,
    view: View,
}

/// One read, under way or answered.
struct Flight {
    started: Instant,
    /// The answer and when it expires.
    answer: OnceCell<(Result<Value, PrReadError>, Instant)>,
}

impl Flight {
    /// Whether a new reader may share it. A failure answers only the readers that waited for it.
    fn shared(&self, now: Instant) -> bool {
        self.answer
            .get()
            .is_none_or(|(answer, expires_at)| answer.is_ok() && now < *expires_at)
    }
}

/// Bounded short-TTL in-memory cache for pull request views (detail, activity, diff) and their viewer overlays.
#[derive(Clone, Default)]
pub struct DetailCache {
    flights: Arc<Mutex<HashMap<Key, Arc<Flight>>>>,
}

impl DetailCache {
    fn flights(&self) -> MutexGuard<'_, HashMap<Key, Arc<Flight>>> {
        self.flights.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Answers a view from the cache, from a read already under way, or with `fetch`.
    pub(crate) async fn read<F>(
        &self,
        project_id: i64,
        number: i64,
        view: View,
        fetch: impl FnOnce() -> F,
    ) -> Result<Value, PrReadError>
    where
        F: Future<Output = Result<Value, PrReadError>>,
    {
        let flight = self.flight(Key {
            project_id,
            number,
            view,
        });
        // When the reader that fetches goes away, the next one that waits takes over.
        let (answer, _) = flight
            .answer
            .get_or_init(|| async {
                let answer = fetch().await;
                (answer, Instant::now() + TTL)
            })
            .await;
        answer.clone()
    }

    /// The flight a new reader of `key` joins.
    fn flight(&self, key: Key) -> Arc<Flight> {
        let now = Instant::now();
        let mut flights = self.flights();
        if let Some(flight) = flights.get(&key)
            && flight.shared(now)
        {
            return Arc::clone(flight);
        }
        // Without an answer or a reader, a flight was abandoned.
        flights.retain(|_, flight| {
            flight.shared(now) && (flight.answer.initialized() || Arc::strong_count(flight) > 1)
        });
        let overlay = key.view.is_overlay();
        let alike = || {
            flights
                .iter()
                .filter(|(key, _)| key.view.is_overlay() == overlay)
        };
        if alike().count() >= MAX
            && let Some(oldest) = alike()
                .min_by_key(|(_, flight)| (!flight.answer.initialized(), flight.started))
                .map(|(key, _)| key.clone())
        {
            flights.remove(&oldest);
        }
        let flight = Arc::new(Flight {
            started: now,
            answer: OnceCell::new(),
        });
        flights.insert(key, Arc::clone(&flight));
        flight
    }

    /// Evicts the views of one pull request that `change` can alter, reads under way included.
    pub fn invalidate_change(&self, project_id: i64, number: i64, change: Change) {
        self.flights().retain(|key, _| {
            key.project_id != project_id || key.number != number || !key.view.shows(change)
        });
    }

    /// Evicts every view of one pull request.
    pub fn invalidate_pr(&self, project_id: i64, number: i64) {
        self.flights()
            .retain(|key, _| key.project_id != project_id || key.number != number);
    }

    /// Evicts every view of one project.
    pub fn invalidate_project(&self, project_id: i64) {
        self.flights().retain(|key, _| key.project_id != project_id);
    }

    /// Evicts every view (e.g. on installation change).
    pub fn clear(&self) {
        self.flights().clear();
    }
}

#[cfg(test)]
#[path = "cache_tests.rs"]
mod tests;
