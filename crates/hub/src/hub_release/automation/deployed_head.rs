//! Deployment credit for commits that need no Hub release of their own (`task/publish-and-merge`).
//!
//! A Hub release verifies the merged tasks it contains. A merge that changed only docs, tests or Conn publishes no Hub
//! build, and one that changed only the Agent reaches production through the fleet rollout, so neither would be credited
//! until a later, unrelated Hub release. Here the newest main commit that the serving Hub and the rolled-out Agent fully
//! cover ([`deployed_through`](crate::github::release::Settings::deployed_through)) is reported as
//! what the serving release verified.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::Utc;
use orbit_extension::{DeploymentOutcome, DeploymentSettled, DeploymentSource};
use tokio::time::{self, Instant};

use super::{CHECK_TIMEOUT, fleet, records};
use crate::{AppState, db::Result, github::GitHubError, hub_release::Service};

/// How long one commit is not reported again. A merge recorded after its commit was reported waits at most this long.
const REPORT_AGAIN: Duration = Duration::from_secs(10 * 60);

static RUNNING: AtomicBool = AtomicBool::new(false);
static REPORTED: Mutex<Option<(DeployedHead, Instant)>> = Mutex::new(None);

/// A main commit and the release that covers it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DeployedHead {
    commit: String,
    release: i64,
}

/// Reports the deployed head in the background, one run at a time, so it never delays a release.
pub(super) fn spawn(app_state: AppState, release: Service) {
    if RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    let running = Running;
    laravel::task::spawn(async move {
        let _running = running;
        if let Err(err) = report(&app_state, &release).await {
            tracing::warn!(%err, "could not credit deployed main commits");
        }
    });
}

/// Lets the next run start, also when this one panicked.
struct Running;

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::Release);
    }
}

async fn report(app_state: &AppState, release: &Service) -> Result<()> {
    let Ok(current) = release.settings.current() else {
        return Ok(());
    };
    let head = find(&current.commit, async |hub, agent| {
        time::timeout(
            CHECK_TIMEOUT,
            release
                .source
                .deployed_through(&app_state.github_api, &hub, agent.as_deref()),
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

/// The deployed head while the Hub serves `hub`. `None` while a release is open, or when `hub` never verified.
async fn find<F>(
    hub: &str,
    deployed_through: impl FnOnce(String, Option<String>) -> F,
) -> Result<Option<DeployedHead>>
where
    F: Future<Output = crate::github::Result<Option<String>>>,
{
    if records::active().await? {
        return Ok(None);
    }
    let Some(record) = records::verified(hub).await? else {
        return Ok(None);
    };
    let agent = fleet::state().await?.last_rolled_out_agent_sha;
    let commit = match deployed_through(hub.to_owned(), agent).await {
        Ok(commit) => commit,
        Err(error) => {
            tracing::debug!(%error, "could not read which main commits are deployed");
            None
        }
    };
    Ok(commit.map(|commit| DeployedHead {
        commit,
        release: record.id,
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
    use crate::hub_release::ResultRecord;
    use crate::hub_release::records::{Admission, Trigger};

    const HUB: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const AGENT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const HEAD: &str = "cccccccccccccccccccccccccccccccccccccccc";

    #[laravel::test(app = crate::app::testing)]
    async fn only_a_settled_verified_hub_reports_the_head_it_covers(_app: Application) {
        record_serving().await;
        let unread = async |_, _| panic!("nothing to look up");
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
        db::sql("UPDATE hub_fleet_rollout SET last_rolled_out_agent_sha = ?1 WHERE id = 1")
            .unwrap()
            .bind(AGENT)
            .update()
            .await
            .unwrap();

        let unavailable = find(HUB, async |_, _| Err(GitHubError::Unavailable)).await;
        assert_eq!(unavailable.unwrap(), None);
        let head = find(HUB, async |hub, agent| {
            assert_eq!((hub.as_str(), agent.as_deref()), (HUB, Some(AGENT)));
            Ok(Some(HEAD.into()))
        })
        .await
        .unwrap()
        .unwrap();
        let event = settled(head);
        assert_eq!(event.source, DeploymentSource::HubRelease);
        assert_eq!(event.outcome, DeploymentOutcome::Verified);
        assert_eq!(event.release_id, format!("hub_release:{}", record.id));
        assert_eq!(event.target_commit.as_deref(), Some(HEAD));
    }

    #[tokio::test(start_paused = true)]
    async fn the_same_head_is_reported_again_only_after_a_while() {
        let head = |release| DeployedHead {
            commit: HEAD.into(),
            release,
        };
        assert!(is_due(&head(1)));
        assert!(!is_due(&head(1)));
        assert!(is_due(&head(2)), "another release");
        time::advance(REPORT_AGAIN).await;
        assert!(is_due(&head(2)));
    }
}
