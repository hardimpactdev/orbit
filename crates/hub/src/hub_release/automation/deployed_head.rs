//! What the serving Hub release has deployed by now (`task/publish-and-merge`).
//!
//! A Hub release verifies merged tasks when it settles. Two kinds of merge are not deployed, or not in it, at that time:
//!
//! - one that needs a new Agent waits for the fleet, which converges only after the new Hub serves;
//! - one that changes no shipped runtime, such as docs or tests, lands after the release and never gets one.
//!
//! So the serving release is reported as verified again: whenever the fleet's rollout moved on, and at the newest main
//! commit it covers ([`deployed_through`](crate::github::release::Settings::deployed_through)). The Tasks extension
//! decides per merge: a merge that needs Hub, Agent, `orbit-dns` or `orbit-bus` (with or without another runtime) verifies once
//! those Hub-managed runtimes roll out, while a merge that changed only a runtime the Hub does not deploy is recorded
//! `untracked` ([`awaited_rollouts`](super::awaited_rollouts)).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::Utc;
use orbit_extension::{DeploymentOutcome, DeploymentSettled, DeploymentSource};
use tokio::time::{self, Instant};

use super::{CHECK_TIMEOUT, fleet, records};
use crate::{AppState, db::Result, github::GitHubError, hub_release::Service};

/// How long the same state is not reported again. A merge recorded after its commit was reported waits at most this
/// long, and so does one whose needs GitHub did not tell.
const REPORT_AGAIN: Duration = Duration::from_secs(10 * 60);

static WANTED: AtomicBool = AtomicBool::new(false);
static RUNNING: AtomicBool = AtomicBool::new(false);
static REPORTED: Mutex<Option<(DeployedHead, Instant)>> = Mutex::new(None);

/// A main commit, the release that covers it, and what the fleet ran.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DeployedHead {
    commit: String,
    release: i64,
    rolled_out: (Option<String>, Option<String>),
}

/// Reports the deployed head in the background, one run at a time, so it never delays a release. A request during a run
/// starts another one after it, so a rollout that settles meanwhile is not missed.
pub(super) fn spawn(app_state: AppState, release: Service) {
    WANTED.store(true, Ordering::Release);
    laravel::task::spawn(async move {
        while WANTED.load(Ordering::Acquire) {
            let Some(_running) = Running::start(&RUNNING) else {
                return;
            };
            while WANTED.swap(false, Ordering::AcqRel) {
                if let Err(err) = report(&app_state, &release).await {
                    tracing::warn!(%err, "could not credit deployed main commits");
                }
            }
        }
    });
}

/// The one run at a time. Dropped, it lets the next one start, also when this one panicked.
struct Running(&'static AtomicBool);

impl Running {
    /// `None` while another run holds `flag`. Only a run that took the flag may ever make the value: dropping one that
    /// did not would let a third run in beside the first.
    fn start(flag: &'static AtomicBool) -> Option<Self> {
        (!flag.swap(true, Ordering::AcqRel)).then(|| Self(flag))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

async fn report(app_state: &AppState, release: &Service) -> Result<()> {
    let Ok(current) = release.settings.current() else {
        return Ok(());
    };
    let head = find(&current.commit, async |hub| {
        time::timeout(
            CHECK_TIMEOUT,
            release.source.deployed_through(&app_state.github_api, &hub),
        )
        .await
        .unwrap_or(Err(GitHubError::Unavailable))
    })
    .await?;
    if let Some(head) = head
        && is_due(&head)
    {
        orbit_hub_core::extensions::spawn_deployment_settled(settled(head)).await;
    }
    Ok(())
}

/// The deployed head while the Hub serves `hub`: `hub` itself when GitHub cannot tell of a later one. `None` while a
/// release is open, or when `hub` never verified.
async fn find<F>(
    hub: &str,
    deployed_through: impl FnOnce(String) -> F,
) -> Result<Option<DeployedHead>>
where
    F: Future<Output = crate::github::Result<String>>,
{
    if records::active().await? {
        return Ok(None);
    }
    let Some(record) = records::verified(hub).await? else {
        return Ok(None);
    };
    let rolled_out = fleet::state().await?.rolled_out();
    let commit = deployed_through(hub.to_owned())
        .await
        .unwrap_or_else(|error| {
            tracing::debug!(%error, "could not read which main commits are deployed");
            hub.to_owned()
        });
    Ok(Some(DeployedHead {
        commit,
        release: record.id,
        rolled_out,
    }))
}

/// Whether to report `head` now, remembering it when so.
fn is_due(head: &DeployedHead) -> bool {
    let mut reported = REPORTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if reported
        .as_ref()
        .is_some_and(|(last, at)| last == head && at.elapsed() < REPORT_AGAIN)
    {
        return false;
    }
    *reported = Some((head.clone(), Instant::now()));
    true
}

fn settled(head: DeployedHead) -> DeploymentSettled {
    DeploymentSettled {
        source: DeploymentSource::HubRelease,
        project_id: None,
        release_id: format!("hub_release:{}", head.release),
        outcome: DeploymentOutcome::Verified,
        target_commit: Some(head.commit),
        displaced_commit: None,
        settled_at: Utc::now(),
    }
}

#[cfg(test)]
mod tests {
    use laravel::Application;

    use super::*;
    use crate::api::tests::{SERVING_NODE, record_serving};
    use crate::db;
    use crate::github::release::Needs;
    use crate::hub_release::ResultRecord;
    use crate::hub_release::records::{Admission, Trigger};

    const HUB: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const AGENT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const HEAD: &str = "cccccccccccccccccccccccccccccccccccccccc";

    async fn fleet_ran(hub: Option<&str>, agent: Option<&str>) {
        db::sql(
            "UPDATE hub_fleet_rollout
             SET last_rolled_out_hub_sha = ?1, last_rolled_out_agent_sha = ?2 WHERE id = 1",
        )
        .unwrap()
        .bind(hub)
        .bind(agent)
        .update()
        .await
        .unwrap();
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_settled_verified_hub_reports_the_head_it_covers_and_again_after_a_rollout(
        _app: Application,
    ) {
        record_serving().await;
        let unread = async |_| panic!("nothing to look up");
        assert_eq!(find(HUB, unread).await.unwrap(), None, "never verified");

        let (op, record) = db::transaction(async |_| {
            records::admit(
                SERVING_NODE,
                Admission {
                    commit: HUB,
                    trigger: Trigger::Auto,
                    previous: AGENT,
                    restore_from: None,
                },
            )
            .await
        })
        .await
        .unwrap();
        assert_eq!(find(HUB, unread).await.unwrap(), None, "still open");
        records::finish(
            op.id,
            &ResultRecord::verified("/test/backup".into()),
            Utc::now(),
        )
        .await
        .unwrap();

        // Without GitHub the release still covers itself.
        let unavailable = async |_| Err(GitHubError::Unavailable);
        let itself = find(HUB, unavailable).await.unwrap().unwrap();
        assert_eq!(itself.commit, HUB);
        let ahead = async |hub: String| {
            assert_eq!(hub, HUB);
            Ok(HEAD.to_owned())
        };
        let before = find(HUB, ahead).await.unwrap().unwrap();
        fleet_ran(Some(HUB), Some(AGENT)).await;
        let after = find(HUB, ahead).await.unwrap().unwrap();
        assert_ne!(before, after, "a rollout is worth another report");
        let event = settled(after);
        assert_eq!(event.source, DeploymentSource::HubRelease);
        assert_eq!(event.outcome, DeploymentOutcome::Verified);
        assert_eq!(event.release_id, format!("hub_release:{}", record.id));
        assert_eq!(event.target_commit.as_deref(), Some(HEAD));
    }

    /// The fleet runs `rolled out` commits that hold the merge, or not. The Hub itself is not asked about.
    #[laravel::test(app = crate::app::testing)]
    async fn a_merge_waits_for_the_fleet_unless_it_is_known_not_to_need_it(_app: Application) {
        use super::super::AwaitedRollouts;

        let agent = Needs {
            agent: true,
            ..Needs::default()
        };
        let both = Needs { hub: true, ..agent };
        let hub_only = Needs {
            hub: true,
            ..Needs::default()
        };
        let server = Needs {
            server: true,
            ..Needs::default()
        };
        let pure_other = Needs {
            other: true,
            ..Needs::default()
        };
        // Which of the rolled-out commits contain the merge.
        let deployed = async |needs, holding: &[&str]| match super::super::awaited_rollouts(needs)
            .await
            .unwrap()
        {
            AwaitedRollouts::Commits(awaited) => {
                awaited.iter().all(|sha| holding.contains(&sha.as_str()))
            }
            AwaitedRollouts::Waiting | AwaitedRollouts::Untracked => false,
        };
        // A new Hub serves; the fleet never converged, or last did for commits from before the merge.
        for ran in [(None, None), (Some(HUB), Some(AGENT))] {
            fleet_ran(ran.0, ran.1).await;
            assert!(deployed(Some(hub_only), &[]).await);
            assert!(deployed(Some(Needs::default()), &[]).await);
            // Mixed Hub + other verifies on the Hub alone, without waiting on the fleet.
            assert!(
                deployed(
                    Some(Needs {
                        other: true,
                        ..hub_only
                    }),
                    &[]
                )
                .await
            );
            for waits in [
                Some(agent),
                Some(both),
                Some(server),
                Some(Needs {
                    other: true,
                    ..agent
                }),
                Some(Needs {
                    other: true,
                    ..both
                }),
                Some(Needs {
                    other: true,
                    ..server
                }),
                None,
            ] {
                assert!(!deployed(waits, &[]).await, "{waits:?} on {ran:?}");
            }
            // A pure non-Hub merge is always Untracked, and an unknown plan always Waits.
            assert_eq!(
                super::super::awaited_rollouts(Some(pure_other))
                    .await
                    .unwrap(),
                AwaitedRollouts::Untracked,
                "pure other on {ran:?}"
            );
            assert_eq!(
                super::super::awaited_rollouts(None).await.unwrap(),
                AwaitedRollouts::Waiting,
                "unknown on {ran:?}"
            );
        }
        assert!(deployed(Some(agent), &[AGENT]).await);
        assert!(deployed(Some(both), &[AGENT]).await);
        assert!(deployed(Some(server), &[HUB]).await);
        assert!(!deployed(Some(server), &[AGENT]).await);
        // Mixed Hub-managed + other merges verify once their required Hub-managed fleet rollouts contain them.
        assert!(
            deployed(
                Some(Needs {
                    other: true,
                    ..agent
                }),
                &[AGENT]
            )
            .await
        );
        assert!(
            deployed(
                Some(Needs {
                    other: true,
                    ..both
                }),
                &[AGENT]
            )
            .await
        );
        assert!(
            deployed(
                Some(Needs {
                    other: true,
                    ..server
                }),
                &[HUB]
            )
            .await
        );
        assert!(
            !deployed(
                Some(Needs {
                    other: true,
                    ..server
                }),
                &[AGENT]
            )
            .await
        );
        assert!(!deployed(Some(pure_other), &[AGENT, HUB]).await);
        assert!(!deployed(None, &[AGENT, HUB]).await);
    }

    #[test]
    fn a_refused_run_never_ends_the_one_that_holds_the_flag() {
        static FLAG: AtomicBool = AtomicBool::new(false);
        let first = Running::start(&FLAG).expect("nothing runs yet");
        for attempt in ["second", "third"] {
            assert!(Running::start(&FLAG).is_none(), "the {attempt} run");
            assert!(FLAG.load(Ordering::Acquire), "after the {attempt} run");
        }
        drop(first);
        assert!(!FLAG.load(Ordering::Acquire));
        assert!(Running::start(&FLAG).is_some(), "the next run starts");
    }

    #[tokio::test(start_paused = true)]
    async fn the_same_head_is_reported_again_only_after_a_while() {
        let head = |release| DeployedHead {
            commit: HEAD.into(),
            release,
            rolled_out: (None, None),
        };
        assert!(is_due(&head(1)));
        assert!(!is_due(&head(1)));
        assert!(is_due(&head(2)), "another release");
        time::advance(REPORT_AGAIN).await;
        assert!(is_due(&head(2)));
    }
}
