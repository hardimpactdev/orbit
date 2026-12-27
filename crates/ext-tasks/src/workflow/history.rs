//! The completed independent reviews of a delivery loop, as the workflow keeps them.
//!
//! This is the only record of review progress. Dispatch takes the reviewed endpoint and the unresolved findings from it,
//! and the stop rule takes the blocker counts. Only a verdict a reviewer handed in adds a round, once per handoff.

use orbit_proto::instance_check::Commit;
use serde::{Deserialize, Serialize};

use crate::receipt::{Finding, FindingId, Inventory, Review};

/// The completed reviews of one delivery loop. Approval still wins on the last one.
pub(super) const REVIEW_LIMIT: usize = 4;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct History {
    /// Every blocking review since the last approval, oldest first.
    #[serde(default)]
    rounds: Vec<Round>,
    /// How many of `rounds` belong to loops an explicit correction ended. Their findings stay unresolved and their IDs
    /// stay used.
    #[serde(default, skip_serializing_if = "is_zero")]
    ended: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Round {
    /// The review handoff. `None` for a round counted before the history was kept.
    handoff: Option<i64>,
    commit: Option<Commit>,
    /// Every finding unresolved after the round. `None` when it is not known, which is never the same as none.
    blockers: Option<Vec<Finding>>,
}

/// Why no further repair starts on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stop {
    Limit,
    NotConverging,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires &T"
)]
fn is_zero(value: &usize) -> bool {
    *value == 0
}

impl History {
    /// The history of a workflow saved before it was kept: `count` rounds, of which only the last review can be read.
    pub(super) fn recovered(
        count: usize,
        commit: Commit,
        last: Option<(i64, Vec<Finding>)>,
    ) -> Self {
        let unknown = Round {
            handoff: None,
            commit: None,
            blockers: None,
        };
        let mut rounds = vec![unknown; count.saturating_sub(1)];
        let (handoff, blockers) = last
            .map(|(handoff, mut findings)| {
                for (id, finding) in (1..).zip(&mut findings) {
                    finding.id.get_or_insert(FindingId(id));
                }
                (handoff, findings)
            })
            .unzip();
        rounds.push(Round {
            handoff,
            commit: Some(commit),
            blockers,
        });
        Self { rounds, ended: 0 }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.rounds.is_empty()
    }

    /// The completed reviews of the current loop.
    pub(super) fn completed(&self) -> usize {
        self.rounds.len().saturating_sub(self.ended)
    }

    /// The commit the current loop last had reviewed. `None` until its first review, which covers the whole change.
    pub(super) fn endpoint(&self) -> Option<&Commit> {
        (self.completed() > 0)
            .then(|| self.rounds.last()?.commit.as_ref())
            .flatten()
    }

    /// The findings no review resolved yet, or `None` when the last review's are not known.
    pub(super) fn unresolved(&self) -> Option<&[Finding]> {
        match self.rounds.last() {
            Some(round) => round.blockers.as_deref(),
            None => Some(&[]),
        }
    }

    pub(super) fn inventory(&self) -> Inventory<'_> {
        Inventory {
            unresolved: self.unresolved(),
            used: self
                .rounds
                .iter()
                .flat_map(|round| round.blockers.iter().flatten())
                .filter_map(|finding| finding.id)
                .map(|id| id.0)
                .max()
                .unwrap_or(0),
            repair: self.completed() > 0,
        }
    }

    /// Adds the blocking review of `handoff`, once. An approval ends the loop instead.
    pub(super) fn record(&mut self, handoff: i64, review: &Review) {
        if review.findings().is_empty()
            || self
                .rounds
                .iter()
                .any(|round| round.handoff == Some(handoff))
        {
            return;
        }
        self.rounds.push(Round {
            handoff: Some(handoff),
            commit: Some(review.commit().clone()),
            blockers: Some(review.findings().to_vec()),
        });
    }

    /// Whether the last review ends the automatic repairs: from the second one its blockers must be fewer than the
    /// review before it left. An unknown count is no decrease.
    pub(super) fn stop(&self) -> Option<Stop> {
        let mut rounds = self.current().iter().rev().map(Round::blocking);
        let last = rounds.next()?;
        if self.completed() >= REVIEW_LIMIT {
            return Some(Stop::Limit);
        }
        match (rounds.next()?, last) {
            (Some(before), Some(now)) if now < before => None,
            _ => Some(Stop::NotConverging),
        }
    }

    /// Starts the next loop after an explicit correction. Nothing already found is lost: the first review of the new
    /// loop covers the whole change and also decides the unresolved findings.
    pub(super) fn begin_loop(&mut self) {
        self.ended = self.rounds.len();
    }

    /// Why the loop stopped, with the unresolved blockers after each of its reviews.
    pub(super) fn describe(&self, stop: Stop) -> String {
        let counts: Vec<_> = self
            .current()
            .iter()
            .map(|round| {
                round
                    .blocking()
                    .map_or_else(|| "unknown".to_owned(), |count| count.to_string())
            })
            .collect();
        let counts = counts.join(" → ");
        let rounds = self.completed();
        match stop {
            Stop::Limit => {
                format!(
                    "Review limit reached: {rounds} reviews and still blocked. Unresolved blockers after each review: {counts}."
                )
            }
            Stop::NotConverging => {
                format!(
                    "The repairs are not converging: review {rounds} did not leave fewer blockers than the one before. Unresolved blockers after each review: {counts}."
                )
            }
        }
    }

    fn current(&self) -> &[Round] {
        self.rounds.get(self.ended..).unwrap_or_default()
    }
}

impl Round {
    fn blocking(&self) -> Option<usize> {
        self.blockers.as_ref().map(Vec::len)
    }
}
