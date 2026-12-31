//! When the outgoing app pre-warms an update in the background, and when it retires the warm
//! copy.
//!
//! Once the update check finds a compatible new bundle on disk, an exclusive app launches it
//! as a pre-warmed guest (`--handover-prewarm`): an accessory app with no Dock icon that loads,
//! observes the visible pages, says READY and waits, concealed, for GO. A click on "Update
//! ready" then only revalidates it and sends GO. At most one warm guest runs. It is retired
//! (cancelled through `outcome.json`, so it quits detached and leaves the browser host and the
//! preview tabs alone) when a newer commit is installed, when the installed bundle rolled back
//! to the running commit, when it outlived [`PREWARM_TTL`], when the window can no longer hand
//! over, and when this app quits. A failed pre-warm backs off ([`Planner::backoff`]); it never
//! touches this app or its update button.

use std::time::{Duration, Instant};

/// How long a warm guest may wait for a click before it is retired (and warmed again).
pub(crate) const PREWARM_TTL: Duration = Duration::from_secs(20 * 60);
/// How long a pre-warm waits for READY before it counts as failed.
pub(crate) const PREWARM_READY_TIMEOUT: Duration = Duration::from_secs(60);
/// The wait after the first failed pre-warm; each further failure doubles it.
pub(crate) const PREWARM_BACKOFF_BASE: Duration = Duration::from_secs(30);
/// The longest wait between failed pre-warms.
pub(crate) const PREWARM_BACKOFF_MAX: Duration = Duration::from_secs(10 * 60);

/// Why a warm guest is retired (`handover.log`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetireReason {
    /// A newer commit is installed: the newer one is warmed next.
    NewerCommit,
    /// The installed bundle is the running commit again.
    RolledBack,
    /// The guest outlived [`PREWARM_TTL`].
    Expired,
    /// A window of the app cannot hand over (full screen, in the Dock, hidden).
    Ineligible,
    /// This app quits.
    Shutdown,
    /// The guest did not become ready, or exited.
    Failed,
    /// A click found it unusable (not ready yet, or no longer the process it was).
    Stale,
    /// This app is no longer the exclusive one.
    NotExclusive,
    /// It observed no CEF host, and this app runs or starts one now: it could never observe it.
    HostStarted,
}

impl RetireReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::NewerCommit => "newer_commit",
            Self::RolledBack => "rolled_back",
            Self::Expired => "expired",
            Self::Ineligible => "ineligible",
            Self::Shutdown => "shutdown",
            Self::Failed => "failed",
            Self::Stale => "stale",
            Self::NotExclusive => "not_exclusive",
            Self::HostStarted => "host_started",
        }
    }
}

/// The warm guest, as the planner sees it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Warm<'a> {
    /// The commit it runs.
    pub(crate) commit: &'a str,
    pub(crate) warmed_at: Instant,
}

/// What the update check saw and how this app stands, at one poll.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Poll<'a> {
    /// This app alone owns itself ([`super::exclusive`]).
    pub(crate) exclusive: bool,
    /// The commit installed on disk when it differs from the running one.
    pub(crate) installed: Option<&'a str>,
    /// Every window of the app can hand over now.
    pub(crate) eligible: bool,
    /// A handover is under way: the warm guest is left alone.
    pub(crate) committing: bool,
}

/// What to do with the warm guest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// Nothing runs and nothing starts.
    Idle,
    /// The warm guest stays.
    Keep,
    /// Pre-warm this commit.
    Start(String),
    /// Retire the warm guest, then pre-warm `then` when given.
    Retire {
        reason: RetireReason,
        then: Option<String>,
    },
}

/// Decides, at each poll, whether to pre-warm, keep or retire, and backs failures off.
#[derive(Debug)]
pub(crate) struct Planner {
    ttl: Duration,
    failures: u32,
    retry_at: Option<Instant>,
}

impl Default for Planner {
    fn default() -> Self {
        Self::new(PREWARM_TTL)
    }
}

impl Planner {
    /// A planner whose warm guests live `ttl` (tests pass a short one).
    pub(crate) fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            failures: 0,
            retry_at: None,
        }
    }

    /// The wait after `failures` failed pre-warms in a row: doubling from
    /// [`PREWARM_BACKOFF_BASE`], at most [`PREWARM_BACKOFF_MAX`].
    pub(crate) fn backoff(failures: u32) -> Duration {
        let doublings = failures.saturating_sub(1).min(16);
        PREWARM_BACKOFF_BASE
            .saturating_mul(1 << doublings)
            .min(PREWARM_BACKOFF_MAX)
    }

    /// A pre-warm failed at `now`: the next one waits.
    pub(crate) fn note_failure(&mut self, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        self.retry_at = Some(now + Self::backoff(self.failures));
    }

    /// A pre-warm became ready: failures are forgotten.
    pub(crate) fn note_ready(&mut self) {
        self.failures = 0;
        self.retry_at = None;
    }

    /// Whether a pre-warm may start at `now`.
    pub(crate) fn may_start(&self, now: Instant) -> bool {
        self.retry_at.is_none_or(|at| now >= at)
    }

    pub(crate) fn failures(&self) -> u32 {
        self.failures
    }

    /// What to do with `warm` (none runs when `None`) at `now`, after `poll`.
    pub(crate) fn decide(&self, warm: Option<Warm<'_>>, poll: Poll<'_>, now: Instant) -> Action {
        let startable = |commit: &str| {
            (poll.exclusive && poll.eligible && !poll.committing && self.may_start(now))
                .then(|| commit.to_owned())
        };
        let Some(warm) = warm else {
            return poll
                .installed
                .and_then(startable)
                .map_or(Action::Idle, Action::Start);
        };
        if poll.committing {
            return Action::Keep;
        }
        let retire = |reason, then| Action::Retire { reason, then };
        if !poll.exclusive {
            return retire(RetireReason::NotExclusive, None);
        }
        match poll.installed {
            None => retire(RetireReason::RolledBack, None),
            Some(installed) if installed != warm.commit => {
                retire(RetireReason::NewerCommit, startable(installed))
            }
            Some(_) if !poll.eligible => retire(RetireReason::Ineligible, None),
            Some(_) if now.saturating_duration_since(warm.warmed_at) >= self.ttl => {
                retire(RetireReason::Expired, None)
            }
            Some(_) => Action::Keep,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn poll(installed: Option<&str>) -> Poll<'_> {
        Poll {
            exclusive: true,
            installed,
            eligible: true,
            committing: false,
        }
    }

    #[test]
    fn a_compatible_update_starts_one_prewarm_only_where_it_may() {
        let planner = Planner::default();
        let now = Instant::now();
        assert_eq!(planner.decide(None, poll(None), now), Action::Idle);
        assert_eq!(
            planner.decide(None, poll(Some(A)), now),
            Action::Start(A.to_owned())
        );
        for blocked in [
            Poll {
                exclusive: false,
                ..poll(Some(A))
            },
            Poll {
                eligible: false,
                ..poll(Some(A))
            },
            Poll {
                committing: true,
                ..poll(Some(A))
            },
        ] {
            assert_eq!(
                planner.decide(None, blocked, now),
                Action::Idle,
                "{blocked:?}"
            );
        }
        let warm = Warm {
            commit: A,
            warmed_at: now,
        };
        assert_eq!(
            planner.decide(Some(warm), poll(Some(A)), now),
            Action::Keep,
            "at most one warm guest"
        );
    }

    #[test]
    fn a_warm_guest_retires_on_a_newer_commit_rollback_expiry_or_ineligibility() {
        let planner = Planner::new(Duration::from_secs(60));
        let now = Instant::now();
        let warm = Warm {
            commit: A,
            warmed_at: now,
        };
        assert_eq!(
            planner.decide(Some(warm), poll(Some(B)), now),
            Action::Retire {
                reason: RetireReason::NewerCommit,
                then: Some(B.to_owned())
            },
            "the newer commit is warmed next"
        );
        assert_eq!(
            planner.decide(Some(warm), poll(None), now),
            Action::Retire {
                reason: RetireReason::RolledBack,
                then: None
            },
            "check_for_update found the running commit again"
        );
        let ineligible = Poll {
            eligible: false,
            ..poll(Some(A))
        };
        assert_eq!(
            planner.decide(Some(warm), ineligible, now),
            Action::Retire {
                reason: RetireReason::Ineligible,
                then: None
            }
        );
        assert_eq!(
            planner.decide(Some(warm), poll(Some(A)), now + Duration::from_secs(59)),
            Action::Keep
        );
        assert_eq!(
            planner.decide(Some(warm), poll(Some(A)), now + Duration::from_secs(60)),
            Action::Retire {
                reason: RetireReason::Expired,
                then: None
            },
            "the injected TTL bounds the warm guest"
        );
        let committing = Poll {
            committing: true,
            ..poll(None)
        };
        assert_eq!(
            planner.decide(Some(warm), committing, now),
            Action::Keep,
            "a handover under way keeps its guest"
        );
        let guest = Poll {
            exclusive: false,
            ..poll(Some(A))
        };
        assert_eq!(
            planner.decide(Some(warm), guest, now),
            Action::Retire {
                reason: RetireReason::NotExclusive,
                then: None
            }
        );
    }

    #[test]
    fn failed_prewarms_back_off_boundedly_and_ready_resets_it() {
        assert_eq!(Planner::backoff(1), PREWARM_BACKOFF_BASE);
        assert_eq!(Planner::backoff(2), PREWARM_BACKOFF_BASE * 2);
        assert_eq!(Planner::backoff(3), PREWARM_BACKOFF_BASE * 4);
        assert_eq!(Planner::backoff(40), PREWARM_BACKOFF_MAX, "bounded");
        let mut planner = Planner::default();
        let now = Instant::now();
        planner.note_failure(now);
        assert!(!planner.may_start(now));
        assert_eq!(planner.decide(None, poll(Some(A)), now), Action::Idle);
        let later = now + PREWARM_BACKOFF_BASE;
        assert_eq!(
            planner.decide(None, poll(Some(A)), later),
            Action::Start(A.to_owned())
        );
        planner.note_failure(later);
        assert_eq!(planner.failures(), 2);
        assert!(!planner.may_start(later + PREWARM_BACKOFF_BASE));
        assert!(planner.may_start(later + PREWARM_BACKOFF_BASE * 2));
        planner.note_ready();
        assert!(planner.may_start(later) && planner.failures() == 0);
    }
}
